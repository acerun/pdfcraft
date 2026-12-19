#!/usr/bin/env python3
"""Phase 0 benchmark fixture generator, subprocess RAM sampler, and report comparator.

Drives `review_bench` and `ui_bench` for the pdfcraft Read + Comment Review
performance overhaul:
  - Deterministically generates and caches benchmark fixtures in `--fixtures-dir`
    (guarded by `fixtures_v1.json`).
  - Samples child-process WorkingSetSize / PeakWorkingSetSize externally via
    Win32 `psapi.GetProcessMemoryInfo` (or `/proc/<pid>/status` on Linux) using
    the `MARK <label>` -> `GO` stdin/stdout handshake.
  - Parses `BENCH_JSON:{...}` payloads, writes `<out-dir>/<phase>.json`, and
    prints a Markdown BEFORE vs AFTER comparison table against `baseline.json`.
"""

from __future__ import annotations

import argparse
import ctypes
import datetime as dt
import io
import json
import math
import os
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import uuid
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import fitz  # PyMuPDF

try:
    from PIL import Image, ImageDraw
except ImportError:  # pragma: no cover - optional fallback uses fitz.Pixmap
    Image = None
    ImageDraw = None


# ── Constants ────────────────────────────────────────────────────────────────

FIXTURES_VERSION = "v1"
MARKER_FILENAME = "fixtures_v1.json"

DEFAULT_RM_PDF = r"C:\Users\run\OneDrive\Desktop\TProject\tmp\pdf_review\for_test\S32K3xxRM.pdf"
DEFAULT_FIXTURES_DIR = Path("target") / "bench-fixtures"
DEFAULT_OUT_DIR = Path("target") / "bench"

SHELL_PDF_NAME = "S32K3xxRM_review_shell.pdf"
EMBEDDED_PDF_NAME = "S32K3xxRM_400comments_embedded.pdf"
SYNTH_PDF_NAME = "synth_50mb_scan_cad.pdf"
REVIEW_DIR_400_NAME = "review_dir_400"
REVIEW_DIR_600_NAME = "review_dir_600"

REVIEW_ID = "bench400review000000000000000001"
INITIATOR_EMAIL = "lead.reviewer@example.com"
REVIEW_NS = "http://ns.adobe.com/Acrobat/RSS/Reviews/"
XFDF_NS = "http://ns.adobe.com/xfdf/"
UUID_NAMESPACE = uuid.UUID("7f31c6c0-4d8e-5a72-9b14-400600000001")

# Base timestamp: 2026-12-18 10:00:00 +08:00
TZ_UTC8 = dt.timezone(dt.timedelta(hours=8))
BASE_TIME = dt.datetime(2026, 12, 18, 10, 0, 0, tzinfo=TZ_UTC8)

WEEKDAYS = ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")
MONTHS = ("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")

REVIEWERS_400 = [
    ("Alice Chen", "alice@example.com", "alice.at.example.com.xml", 72),
    ("Bob Zhang", "bob@example.com", "bob.at.example.com.xml", 72),
    ("Carol Wang", "carol@example.com", "carol.at.example.com.xml", 72),
    ("David Liu", "david@example.com", "david.at.example.com.xml", 72),
    ("Erin Zhao", "erin@example.com", "erin.at.example.com.xml", 72),
    ("Me Reviewer", "me.reviewer@example.com", "me.reviewer.at.example.com.xml", 40),
]

REVIEWERS_600_EXTRA = [
    ("Frank Wu", "frank@example.com", "frank.at.example.com.xml", 50),
    ("Grace Lin", "grace@example.com", "grace.at.example.com.xml", 50),
    ("Henry Sun", "henry@example.com", "henry.at.example.com.xml", 50),
    ("Ivy Zhou", "ivy@example.com", "ivy.at.example.com.xml", 50),
]

REVIEW_COMMENTS_POOL = [
    "核对寄存器复位值 (Check reset value)\nVerify bitfield [31:16] & reserved bits.",
    "时钟树分频系数与数据手册不一致 (Clock divider mismatch)\nExpected <= 160 MHz in RUN mode.",
    "确认 CANFD_CTRL 位域定义 (Verify CANFD_CTRL bitfield)\nNeed alignment with RM Rev.8 table.",
    "外设基地址偏移量需复核 (Check peripheral base offset)\nCompare 0x4030_0000 vs memory map.",
    "中断向量号与 NVIC 表存在差异 (IRQ number discrepancy)\nCross-check DMA_CH0..CH31 entries.",
    "低功耗模式下唤醒源说明不够清晰 (Clarify STANDBY wakeup source)\nAdd WKPU timing constraint.",
    "电源域供电顺序建议补充图示 (Add power-up sequencing note)\nVDD_HV_A < VDD_HV_B ramp check.",
    "安全启动 HSE 接口描述缺漏错误码 (Missing HSE error codes)\nDocument status flags [7:0].",
    "FlexIO 移位器触发源列表不完整 (Incomplete FlexIO trigger list)\nCheck TRGMUX input mapping.",
    "eMIOS 通道计数模式边界条件需明确 (Clarify eMIOS counter wrap)\nSpecify reload latency >= 2 cycles.",
    "ADC 采样保持时间公式缺少单位 (Missing units in ADC sample time)\nAdd R_in & C_s worst-case note.",
    "LPSPI 主从切换时序参数需确认 (Verify LPSPI CS-to-SCK delay)\nCross-check DS Table 42.",
]

REPLY_COMMENTS_POOL = [
    "已核对 RTL 代码，确认复位值为 0x0000_0001。\nConfirmed against RTL spec.",
    "同意修改，下一版 RM 将同步更新表格。\nAgreed, will update in next revision.",
    "请补充边界条件测试数据 (Please attach corner-case timing).\nCheck -40C to +125C range.",
    "此处与硬件团队确认过，需保留兼容说明。\nVerified with HW team; add legacy note.",
    "已提交勘误追踪单，待文档评审闭环。\nLogged in errata tracker for Rev.9.",
]

REVIEW_STATES = ("Accepted", "Rejected", "Completed")


# ── XML, Timestamp & PDF String Helpers ──────────────────────────────────────


def xml_escape_ascii(text: str) -> str:
    """Escape XML specials and encode non-ASCII codepoints as decimal entities (`&#xxxx;`)."""
    out: list[str] = []
    for ch in text:
        if ch == "&":
            out.append("&amp;")
        elif ch == "<":
            out.append("&lt;")
        elif ch == ">":
            out.append("&gt;")
        elif ch == '"':
            out.append("&quot;")
        elif ch == "'":
            out.append("&apos;")
        elif ord(ch) > 127:
            out.append(f"&#{ord(ch)};")
        else:
            out.append(ch)
    return "".join(out)


def xml_escape_attr(text: str) -> str:
    """Escape XML attribute/text specials (`craft_xml::esc_attr` equivalent)."""
    return (
        text.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace('"', "&quot;")
        .replace("'", "&apos;")
    )


def build_description_xhtml(text: str) -> str:
    """Build inner XFA XHTML `<body>` string using decimal entities and `&#13;` line breaks."""
    norm = text.replace("\r\n", "\n").replace("\r", "\n")
    inner = "&#13;".join(xml_escape_ascii(line) for line in norm.split("\n"))
    if not inner:
        return (
            '<?xml version="1.0"?><body xmlns="http://www.w3.org/1999/xhtml" '
            'xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/" '
            'xfa:APIVersion="Acrobat:25.1.0" xfa:spec="2.0.2" ><p></p></body>'
        )
    return (
        '<?xml version="1.0"?><body xmlns="http://www.w3.org/1999/xhtml" '
        'xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/" '
        'xfa:APIVersion="Acrobat:25.1.0" xfa:spec="2.0.2" >'
        '<p dir="ltr"><span dir="ltr" style="font-size:10.5pt;text-align:left;color:#000000;'
        f'font-weight:normal;font-style:normal">{inner}</span></p></body>'
    )


def format_rfc2822_review(when: dt.datetime) -> str:
    """Format RFC 2822 timestamp with colon timezone offset (`Fri, 18 Dec 2026 10:00:00 +08:00`)."""
    wd = WEEKDAYS[when.weekday()]
    mo = MONTHS[when.month - 1]
    offset = when.utcoffset() or dt.timedelta(0)
    total_sec = int(offset.total_seconds())
    sign = "-" if total_sec < 0 else "+"
    abs_sec = abs(total_sec)
    tz_h, tz_m = divmod(abs_sec // 60, 60)
    return (
        f"{wd}, {when.day:02d} {mo} {when.year:04d} "
        f"{when.hour:02d}:{when.minute:02d}:{when.second:02d} {sign}{tz_h:02d}:{tz_m:02d}"
    )


def format_pdf_date_review(when: dt.datetime) -> str:
    """Format PDF date matching XFDF shared-review attributes (`D:20261218100000+08'00'`)."""
    offset = when.utcoffset() or dt.timedelta(0)
    total_sec = int(offset.total_seconds())
    if total_sec == 0:
        tz = "Z"
    else:
        sign = "-" if total_sec < 0 else "+"
        abs_sec = abs(total_sec)
        tz_h, tz_m = divmod(abs_sec // 60, 60)
        tz = f"{sign}{tz_h:02d}'{tz_m:02d}'"
    return (
        f"D:{when.year:04d}{when.month:02d}{when.day:02d}"
        f"{when.hour:02d}{when.minute:02d}{when.second:02d}{tz}"
    )


def path_to_file_uri(path: Path) -> str:
    """Convert a local directory path to `file:///C:/.../` (or `file:///.../` on POSIX)."""
    resolved = path.resolve()
    posix = resolved.as_posix().rstrip("/")
    quoted = urllib.parse.quote(posix, safe="/:")
    if quoted.startswith("/"):
        return f"file://{quoted}/"
    return f"file:///{quoted}/"


def pdf_literal_string(text: str) -> str:
    """Encode ASCII text as a PDF literal string `(...)`."""
    escaped = (
        text.replace("\\", "\\\\")
        .replace("(", "\\(")
        .replace(")", "\\)")
        .replace("\r", "\\r")
        .replace("\n", "\\n")
    )
    return f"({escaped})"


def make_uuid(seed_key: str) -> str:
    return str(uuid.uuid5(UUID_NAMESPACE, seed_key))


# ── Shared Review XML Generation ─────────────────────────────────────────────


@dataclass
class CommentSpec:
    uuid: str
    tag: str  # highlight | text | underline | strikeout | square | freetext
    page: int  # 0-based
    rect: tuple[float, float, float, float]  # x0, y0, x1, y1
    contents: str
    when: dt.datetime
    author_name: str
    author_email: str
    in_reply_to: str = ""
    state: str = ""
    state_model: str = ""
    page_width: float = 612.0


def title_type_label(tag: str) -> str:
    return {
        "highlight": "Highlight",
        "underline": "Underline",
        "strikeout": "StrikeOut",
        "text": "Text",
        "square": "Square",
        "freetext": "FreeText",
    }.get(tag, tag)


def serialize_review_item(spec: CommentSpec) -> str:
    """Serialize one `<item>` matching `crates/xfdf/src/shared_review.rs`."""
    review_author = f"{spec.author_name} ({spec.author_email})"
    guid = f"{spec.page}-{spec.uuid}"
    pub_date = format_rfc2822_review(spec.when)
    pdf_date = format_pdf_date_review(spec.when)

    x0, y0, x1, y1 = spec.rect
    rect_str = f"{x0:.6f},{y0:.6f},{x1:.6f},{y1:.6f}"
    coords_str = (
        f"{x0:.6f},{y1:.6f},{x1:.6f},{y1:.6f},"
        f"{x0:.6f},{y0:.6f},{x1:.6f},{y0:.6f}"
    )

    attrs: dict[str, str] = {
        "creationdate": pdf_date,
        "date": pdf_date,
        "name": spec.uuid,
        "page": str(spec.page),
        "rect": rect_str,
        "reftype": "R",
        "title": review_author,
    }

    children_parts: list[str] = []
    if spec.tag == "highlight":
        attrs["color"] = "#ffd100"
        attrs["coords"] = coords_str
        attrs["flags"] = "print"
        attrs["intent"] = "Highlight"
        attrs["opacity"] = "0.400000"
        attrs["subject"] = "Highlight"
    elif spec.tag == "underline":
        attrs["color"] = "#2e7d32"
        attrs["coords"] = coords_str
        attrs["flags"] = "print"
        attrs["intent"] = "Underline"
        attrs["subject"] = "Underline"
    elif spec.tag == "strikeout":
        attrs["color"] = "#d32f2f"
        attrs["coords"] = coords_str
        attrs["flags"] = "print"
        attrs["intent"] = "StrikeOut"
        attrs["subject"] = "Cross-Out"
    elif spec.tag == "square":
        attrs["color"] = "#1565c0"
        attrs["flags"] = "print"
        attrs["subject"] = "Rectangle"
        attrs["width"] = "1.5"
    elif spec.tag == "freetext":
        attrs["color"] = "#fff8e1"
        attrs["flags"] = "print"
        attrs["intent"] = "FreeTextTypewriter"
        attrs["subject"] = "Text Box"
        attrs["width"] = "1"
        children_parts.append(f"<m:contents>{xml_escape_ascii(spec.contents)}</m:contents>")
        children_parts.append("<m:defaultappearance>0 0 0 rg /Helv 10 Tf</m:defaultappearance>")
        children_parts.append(
            "<m:defaultstyle>font: Helvetica,sans-serif 10.0pt; text-align:left; color:#000000</m:defaultstyle>"
        )
    elif spec.tag == "text":
        attrs["color"] = "#ffd100"
        attrs["icon"] = "Comment"
        attrs["intent"] = "Text"
        attrs["subject"] = "Sticky Note"
        if spec.state and spec.state_model:
            attrs["flags"] = "hidden,print"
            attrs["state"] = spec.state
            attrs["statemodel"] = spec.state_model
        else:
            attrs["flags"] = "print"
        if spec.in_reply_to:
            attrs["inreplyto"] = spec.in_reply_to

    popup_y0 = max(0.0, y1 - 114.0)
    popup_rect = f"{spec.page_width:.6f},{popup_y0:.6f},{spec.page_width + 204.0:.6f},{y1:.6f}"
    children_parts.append(f'<m:popup rect="{popup_rect}"/>\n')

    attr_str = " ".join(f'{k}="{xml_escape_attr(v)}"' for k, v in sorted(attrs.items()))
    attr_str += f' xmlns:m="{XFDF_NS}"'

    desc_xhtml = build_description_xhtml(spec.contents)
    desc_escaped = xml_escape_attr(desc_xhtml)
    rss_title = xml_escape_ascii(f"{title_type_label(spec.tag)} Annotation by {review_author}")
    rss_author = xml_escape_ascii(review_author)

    return (
        f"<item><title>{rss_title}</title>\n"
        f"<link></link>\n"
        f"<guid>{guid}</guid>\n"
        f"<author>{rss_author}</author>\n"
        f"<description>{desc_escaped}</description>\n"
        f"<pubDate>{pub_date}</pubDate>\n"
        f"<m:{spec.tag} {attr_str}>{''.join(children_parts)}</m:{spec.tag}>\n"
        f"</item>"
    )


def build_reviewer_xml(
    pdf_name: str,
    author_name: str,
    author_email: str,
    items: list[CommentSpec],
    build_time: dt.datetime,
) -> str:
    """Build a complete Adobe Shared Review RSS 2.0 + XFDF XML document."""
    pdf_esc = xml_escape_ascii(pdf_name)
    email_esc = xml_escape_ascii(author_email)
    name_esc = xml_escape_ascii(author_name)
    init_esc = xml_escape_ascii(INITIATOR_EMAIL)
    rid_esc = xml_escape_ascii(REVIEW_ID)
    last_build = format_rfc2822_review(build_time)

    header = (
        '<?xml version="1.0"?>\n'
        f"<rss version=\"2.0\"><channel><title>Comments on {pdf_esc} by {email_esc}</title>\n"
        f"<link>acrobat:Review?reviewID={rid_esc}</link>\n"
        "<ttl>60</ttl>\n"
        f"<description>These are comments made by {email_esc} for the review of {pdf_esc}</description>\n"
        f"<lastBuildDate>{last_build}</lastBuildDate>\n"
        "<generator>Acrobat SOAP </generator>\n"
        f'<m:reviewInfo xmlns:m="{REVIEW_NS}"><m:initiator>{init_esc}</m:initiator>\n'
        f"<m:reviewID>{rid_esc}</m:reviewID>\n"
        "<m:reviewer><m:corporation>PdfCraftBench</m:corporation>\n"
        f"<m:displayName>{name_esc}</m:displayName>\n"
        f"<m:email>{email_esc}</m:email>\n"
        "<m:isAdmin>false</m:isAdmin>\n"
        "<m:title>Reviewer</m:title>\n"
        "</m:reviewer>\n"
        "<m:versionInfo>26</m:versionInfo>\n"
        "</m:reviewInfo>\n"
    )
    body = "\n".join(serialize_review_item(it) for it in items)
    if body:
        body += "\n"
    return f"{header}{body}</channel>\n</rss>\n"


def select_target_pages(page_count: int) -> list[int]:
    """Select 90+ deterministic 0-based page indices spanning the whole RM PDF."""
    anchors = [0, 1, 2, 5, 10, 15, 20, 25, 30, 40, 50]
    grid = list(range(100, 3401, 50))  # 67 pages: 100, 150, ..., 3400
    extras = [75, 125, 225, 325, 425, 525, 625, 725, 825, 925, 1025, 3450, 3470]
    candidates = sorted({p for p in (anchors + grid + extras) if p < page_count})
    if len(candidates) < min(90, page_count):
        step = max(1, page_count // max(1, min(90, page_count)))
        candidates = sorted(set(candidates) | set(range(0, page_count, step)))
    return candidates


def compute_slot_rect(
    tag: str, slot_idx: int, page_w: float, page_h: float
) -> tuple[float, float, float, float]:
    """Place annotations deterministically within valid page bounds."""
    margin_x = 64.0
    usable_w = max(180.0, page_w - 128.0)
    col = slot_idx % 2
    row = (slot_idx // 2) % 14
    y_top = max(110.0, page_h - 90.0 - row * 44.0)
    x0 = margin_x + col * (usable_w * 0.48)

    if tag in ("highlight", "underline", "strikeout"):
        x1 = min(page_w - 48.0, x0 + 180.0 + (slot_idx % 5) * 18.0)
        return (x0, y_top - 12.0, x1, y_top)
    if tag == "text":
        return (x0, y_top - 24.0, x0 + 24.0, y_top)
    if tag == "square":
        return (x0, y_top - 36.0, min(page_w - 48.0, x0 + 120.0), y_top)
    # freetext
    return (x0, y_top - 34.0, min(page_w - 48.0, x0 + 195.0), y_top)


def build_batch_items(
    *,
    prefix: str,
    reviewers: list[tuple[str, str, str, int]],
    kind_plan: list[str],
    target_pages: list[int],
    page_sizes: dict[int, tuple[float, float]],
    base_time: dt.datetime,
    existing_roots: list[CommentSpec],
) -> tuple[dict[str, list[CommentSpec]], list[CommentSpec]]:
    """Build exact deterministic comment items distributed across reviewers."""
    # Distribute reviewer quotas evenly across the entire 0..N-1 schedule using
    # proportional pacing so every reviewer (including me.reviewer) gets a
    # realistic mix of highlights, notes, markups, shapes, replies, and states.
    reviewer_slots: list[tuple[str, str, str]] = []
    assigned = [0] * len(reviewers)
    quotas = [count for _, _, _, count in reviewers]
    total_slots = sum(quotas)
    for _ in range(total_slots):
        best_i = min(
            (i for i in range(len(reviewers)) if assigned[i] < quotas[i]),
            key=lambda i: ((assigned[i] + 0.5) / quotas[i], i),
        )
        assigned[best_i] += 1
        r_name, r_email, fname, _ = reviewers[best_i]
        reviewer_slots.append((r_name, r_email, fname))

    if len(reviewer_slots) != len(kind_plan):
        raise ValueError(
            f"Reviewer quota total ({len(reviewer_slots)}) != kind plan ({len(kind_plan)})"
        )

    per_file: dict[str, list[CommentSpec]] = {fname: [] for _, _, fname, _ in reviewers}
    page_slot_counter: dict[int, int] = {}
    new_roots: list[CommentSpec] = []
    all_roots: list[CommentSpec] = list(existing_roots)

    root_kinds = [k for k in kind_plan if k not in ("reply", "state")]
    thread_kinds = [k for k in kind_plan if k in ("reply", "state")]
    ordered_kinds = root_kinds + thread_kinds

    for idx, (kind, (r_name, r_email, fname)) in enumerate(zip(ordered_kinds, reviewer_slots)):
        item_uuid = make_uuid(f"{prefix}:{idx:04d}:{kind}:{r_email}")
        when = base_time + dt.timedelta(seconds=idx * 17)

        if kind in ("highlight", "text", "underline", "strikeout", "square", "freetext"):
            page = target_pages[idx % len(target_pages)]
            slot = page_slot_counter.get(page, 0)
            page_slot_counter[page] = slot + 1
            pw, ph = page_sizes.get(page, (612.0, 792.0))
            rect = compute_slot_rect(kind, slot, pw, ph)
            base_msg = REVIEW_COMMENTS_POOL[idx % len(REVIEW_COMMENTS_POOL)]
            contents = f"[{prefix.upper()}-{idx + 1:03d}] {base_msg}"
            spec = CommentSpec(
                uuid=item_uuid,
                tag=kind,
                page=page,
                rect=rect,
                contents=contents,
                when=when,
                author_name=r_name,
                author_email=r_email,
                page_width=pw,
            )
            per_file[fname].append(spec)
            new_roots.append(spec)
            all_roots.append(spec)
        elif kind == "reply":
            # Choose a deterministic root authored by a DIFFERENT reviewer.
            peer_roots = [rt for rt in all_roots if rt.author_email != r_email]
            parent = peer_roots[(idx * 7) % len(peer_roots)]
            reply_time = max(when, parent.when + dt.timedelta(minutes=5 + (idx % 30)))
            px0, py0, _, py1 = parent.rect
            rect = (px0, max(10.0, py1 - 24.0), px0 + 24.0, max(34.0, py1))
            msg = REPLY_COMMENTS_POOL[idx % len(REPLY_COMMENTS_POOL)]
            spec = CommentSpec(
                uuid=item_uuid,
                tag="text",
                page=parent.page,
                rect=rect,
                contents=f"[Reply #{idx + 1}] {msg}",
                when=reply_time,
                author_name=r_name,
                author_email=r_email,
                in_reply_to=parent.uuid,
                page_width=parent.page_width,
            )
            per_file[fname].append(spec)
        elif kind == "state":
            # Review status transition attached to a root comment.
            peer_roots = [rt for rt in all_roots if rt.author_email != r_email]
            parent = peer_roots[(idx * 11 + 3) % len(peer_roots)]
            state_val = REVIEW_STATES[idx % len(REVIEW_STATES)]
            state_time = max(when, parent.when + dt.timedelta(minutes=15 + (idx % 45)))
            px0, _, _, py1 = parent.rect
            rect = (px0, max(10.0, py1 - 24.0), px0 + 24.0, max(34.0, py1))
            spec = CommentSpec(
                uuid=item_uuid,
                tag="text",
                page=parent.page,
                rect=rect,
                contents=f"Review status set to {state_val}",
                when=state_time,
                author_name=r_name,
                author_email=r_email,
                in_reply_to=parent.uuid,
                state=state_val,
                state_model="Review",
                page_width=parent.page_width,
            )
            per_file[fname].append(spec)
        else:
            raise ValueError(f"Unknown comment kind: {kind}")

    return per_file, new_roots


def generate_review_dirs(
    rm_pdf: Path,
    review_dir_400: Path,
    review_dir_600: Path,
    shell_pdf_name: str,
) -> tuple[int, dict[str, int]]:
    """Generate `review_dir_400/` (400 items) and `review_dir_600/` (600 items)."""
    doc = fitz.open(str(rm_pdf))
    try:
        page_count = len(doc)
        target_pages = select_target_pages(page_count)
        page_sizes = {p: (float(doc[p].rect.width), float(doc[p].rect.height)) for p in target_pages}
    finally:
        doc.close()

    # Exact 400-item distribution: 160 + 100 + 25 + 25 + 20 + 20 + 35 + 15 = 400
    kind_plan_400 = (
        ["highlight"] * 160
        + ["text"] * 100
        + ["underline"] * 25
        + ["strikeout"] * 25
        + ["square"] * 20
        + ["freetext"] * 20
        + ["reply"] * 35
        + ["state"] * 15
    )

    per_file_400, roots_400 = build_batch_items(
        prefix="r400",
        reviewers=REVIEWERS_400,
        kind_plan=kind_plan_400,
        target_pages=target_pages,
        page_sizes=page_sizes,
        base_time=BASE_TIME,
        existing_roots=[],
    )

    if review_dir_400.exists():
        shutil.rmtree(review_dir_400)
    review_dir_400.mkdir(parents=True, exist_ok=True)

    for name, email, fname, _ in REVIEWERS_400:
        items = per_file_400[fname]
        latest = max((it.when for it in items), default=BASE_TIME) + dt.timedelta(seconds=5)
        xml_text = build_reviewer_xml(shell_pdf_name, name, email, items, latest)
        (review_dir_400 / fname).write_text(xml_text, encoding="ascii")

    # `review_dir_600/`: copy all 6 XML files from `review_dir_400/` + 200 extra peer items
    if review_dir_600.exists():
        shutil.rmtree(review_dir_600)
    shutil.copytree(review_dir_400, review_dir_600)

    # Exact +200 remote items across 4 peer XML files: 80 + 48 + 12 + 12 + 10 + 10 + 20 + 8 = 200
    kind_plan_200 = (
        ["highlight"] * 80
        + ["text"] * 48
        + ["underline"] * 12
        + ["strikeout"] * 12
        + ["square"] * 10
        + ["freetext"] * 10
        + ["reply"] * 20
        + ["state"] * 8
    )

    per_file_200, _ = build_batch_items(
        prefix="r600",
        reviewers=REVIEWERS_600_EXTRA,
        kind_plan=kind_plan_200,
        target_pages=target_pages,
        page_sizes=page_sizes,
        base_time=BASE_TIME + dt.timedelta(hours=3),
        existing_roots=roots_400,
    )

    for name, email, fname, _ in REVIEWERS_600_EXTRA:
        items = per_file_200[fname]
        latest = max((it.when for it in items), default=BASE_TIME) + dt.timedelta(seconds=5)
        xml_text = build_reviewer_xml(shell_pdf_name, name, email, items, latest)
        (review_dir_600 / fname).write_text(xml_text, encoding="ascii")

    return page_count, {
        "review_400_items": len(kind_plan_400),
        "review_600_items": len(kind_plan_400) + len(kind_plan_200),
        "distinct_pages": len(target_pages),
    }


def inject_shared_review_js(rm_pdf: Path, shell_pdf: Path, review_dir_400: Path) -> str:
    """Copy `--rm-pdf` and cleanly inject `/Names /JavaScript` `Collab.registerReview(...)`."""
    source_uri = path_to_file_uri(review_dir_400)
    js_code = (
        "Collab.registerReview({\n"
        f'    id: (new String("{REVIEW_ID}")),\n'
        f'    initiator: (new String("{INITIATOR_EMAIL}")),\n'
        f'    source: (new String("{source_uri}")),\n'
        '    driver: (new String("urn://ns.adobe.com/Collaboration/SharedReview/Folder")),\n'
        "    versionInfo: (new Number(26))\n"
        "});"
    )

    shell_pdf.parent.mkdir(parents=True, exist_ok=True)
    tmp_shell = shell_pdf.with_suffix(".pdf.tmp")
    shutil.copy2(rm_pdf, tmp_shell)

    doc = fitz.open(str(tmp_shell))
    try:
        catalog_xref = doc.pdf_catalog()
        action_xref = doc.get_new_xref()
        doc.update_object(
            action_xref,
            f"<< /Type /Action /S /JavaScript /JS {pdf_literal_string(js_code)} >>",
        )
        js_tree_xref = doc.get_new_xref()
        doc.update_object(
            js_tree_xref,
            f"<< /Names [ (CollabReview) {action_xref} 0 R ] >>",
        )

        # Preserve any existing /Names entries (e.g., /Dests and /EmbeddedFiles in S32K3xxRM.pdf).
        names_kind, names_val = doc.xref_get_key(catalog_xref, "Names")
        if names_kind == "xref":
            names_xref = int(names_val.split()[0])
            doc.xref_set_key(names_xref, "JavaScript", f"{js_tree_xref} 0 R")
        elif names_kind == "dict":
            doc.xref_set_key(catalog_xref, "Names/JavaScript", f"{js_tree_xref} 0 R")
        else:
            names_xref = doc.get_new_xref()
            doc.update_object(names_xref, f"<< /JavaScript {js_tree_xref} 0 R >>")
            doc.xref_set_key(catalog_xref, "Names", f"{names_xref} 0 R")

        if doc.can_save_incrementally():
            doc.saveIncr()
        else:
            alt_tmp = shell_pdf.with_suffix(".pdf.clean.tmp")
            doc.save(str(alt_tmp), deflate=True)
            doc.close()
            tmp_shell.unlink(missing_ok=True)
            alt_tmp.replace(shell_pdf)
            return source_uri
    finally:
        if not doc.is_closed:
            doc.close()

    tmp_shell.replace(shell_pdf)
    return source_uri


# ── Synthetic 50 MB Scan + Arch-D CAD Vector PDF Generator ──────────────────


def build_cad_vector_stream(page_idx: int, width: float = 2592.0, height: float = 1728.0) -> bytes:
    """Build a deterministic dense Arch-D CAD content stream (~17,200 stroked vector paths)."""
    rng = random.Random(9000 + page_idx * 131)
    ops: list[str] = ["q", "0.25 w", "0.80 0.83 0.87 RG"]

    # 1. Sheet border & fine engineering grid (~240 paths)
    ops.append(f"36 36 {width - 72:.0f} {height - 72:.0f} re S")
    ops.append(f"48 48 {width - 96:.0f} {height - 96:.0f} re S")
    for gx in range(72, int(width) - 72, 24):
        ops.append(f"{gx} 48 m {gx} {height - 48:.0f} l S")
    for gy in range(72, int(height) - 72, 24):
        ops.append(f"48 {gy} m {width - 48:.0f} {gy} l S")

    # 2. Title block in bottom-right corner (~40 paths)
    ops.append("0.6 w 0.10 0.14 0.22 RG")
    tb_x, tb_y, tb_w, tb_h = width - 520.0, 48.0, 472.0, 210.0
    ops.append(f"{tb_x:.0f} {tb_y:.0f} {tb_w:.0f} {tb_h:.0f} re S")
    for i in range(1, 6):
        y = tb_y + i * 35.0
        ops.append(f"{tb_x:.0f} {y:.0f} m {tb_x + tb_w:.0f} {y:.0f} l S")
    for x_off in (120.0, 260.0, 380.0):
        ops.append(f"{tb_x + x_off:.0f} {tb_y:.0f} m {tb_x + x_off:.0f} {tb_y + tb_h:.0f} l S")

    # 3. Dense PCB/mechanical bus traces & cross-hatching (11,500 paths)
    palette = (
        "0.12 0.25 0.55 RG",
        "0.58 0.14 0.14 RG",
        "0.10 0.44 0.24 RG",
        "0.22 0.22 0.26 RG",
    )
    ops.append("0.30 w")
    for band in range(4):
        ops.append(palette[(band + page_idx) % len(palette)])
        # 2,875 hairline segments / angled polylines per color band = 11,500 paths
        for _ in range(2875):
            x0 = rng.uniform(64.0, width - 80.0)
            y0 = rng.uniform(270.0 if x0 > tb_x - 20.0 else 64.0, height - 64.0)
            dx = rng.uniform(-75.0, 75.0)
            dy = rng.uniform(-55.0, 55.0)
            x1 = min(width - 56.0, max(56.0, x0 + dx))
            y1 = min(height - 56.0, max(56.0, y0 + dy))
            if rng.random() < 0.35:
                xm = (x0 + x1) * 0.5
                ops.append(f"{x0:.1f} {y0:.1f} m {xm:.1f} {y0:.1f} l {x1:.1f} {y1:.1f} l S")
            else:
                ops.append(f"{x0:.1f} {y0:.1f} m {x1:.1f} {y1:.1f} l S")

    # 4. Component footprints / structural rectangles (2,800 paths)
    ops.append("0.35 w 0.15 0.18 0.24 RG")
    for _ in range(2800):
        rx = rng.uniform(70.0, width - 120.0)
        ry = rng.uniform(275.0 if rx > tb_x - 40.0 else 70.0, height - 110.0)
        rw = rng.uniform(6.0, 42.0)
        rh = rng.uniform(6.0, 32.0)
        ops.append(f"{rx:.1f} {ry:.1f} {rw:.1f} {rh:.1f} re S")

    # 5. Concentric vias / bolt-hole circles via 4 cubic Beziers (2,600 paths)
    ops.append("0.28 w 0.08 0.32 0.48 RG")
    kappa = 0.55228475
    for _ in range(2600):
        cx = rng.uniform(80.0, width - 100.0)
        cy = rng.uniform(280.0 if cx > tb_x - 30.0 else 80.0, height - 100.0)
        r = rng.uniform(3.0, 18.0)
        k = r * kappa
        ops.append(
            f"{cx + r:.1f} {cy:.1f} m "
            f"{cx + r:.1f} {cy + k:.1f} {cx + k:.1f} {cy + r:.1f} {cx:.1f} {cy + r:.1f} c "
            f"{cx - k:.1f} {cy + r:.1f} {cx - r:.1f} {cy + k:.1f} {cx - r:.1f} {cy:.1f} c "
            f"{cx - r:.1f} {cy - k:.1f} {cx - k:.1f} {cy - r:.1f} {cx:.1f} {cy - r:.1f} c "
            f"{cx + k:.1f} {cy - r:.1f} {cx + r:.1f} {cy - k:.1f} {cx + r:.1f} {cy:.1f} c h S"
        )

    ops.append("Q")
    return "\n".join(ops).encode("ascii")


def render_scan_jpeg(page_idx: int, quality: int, width: int = 2400, height: int = 3200) -> bytes:
    """Render one deterministic 2400x3200 scanned document page with fine grain & text blocks."""
    rng = random.Random(5000 + page_idx * 97)
    raw_noise = rng.randbytes(width * height)

    if Image is not None and ImageDraw is not None:
        # Map uniform byte noise into subtle realistic paper grain (202..252) in C.
        lut = [202 + (v * 50) // 255 for v in range(256)]
        img = Image.frombytes("L", (width, height), raw_noise).point(lut)
        draw = ImageDraw.Draw(img)

        # Page frame, header bar, two-column technical text blocks, and diagram box
        draw.rectangle([120, 120, width - 120, height - 120], outline=110, width=3)
        draw.rectangle([160, 160, width - 160, 230], fill=65)
        draw.rectangle([160, 255, width - 160, 263], fill=95)

        for row in range(44):
            y = 300 + row * 58
            if row % 9 == 0:
                draw.rectangle([160, y, 1080, y + 26], fill=35)
                continue
            # Left column pseudo-text words
            x = 160
            while x < 1120:
                w_word = rng.randint(42, 160)
                if x + w_word > 1120:
                    break
                draw.rectangle([x, y, x + w_word, y + 18], fill=rng.randint(32, 72))
                x += w_word + rng.randint(14, 28)
            # Right column pseudo-text or register table cells
            if 10 <= row <= 26:
                draw.rectangle([1220, y - 6, width - 160, y + 36], outline=80, width=2)
                for col_x in (1460, 1740, 2000):
                    draw.line([(col_x, y - 6), (col_x, y + 36)], fill=90, width=2)
                draw.rectangle([1240, y + 4, 1430, y + 22], fill=48)
                draw.rectangle([1480, y + 4, 1710, y + 22], fill=58)
                draw.rectangle([1760, y + 4, 1970, y + 22], fill=42)
            else:
                x = 1220
                while x < width - 180:
                    w_word = rng.randint(48, 170)
                    if x + w_word > width - 180:
                        break
                    draw.rectangle([x, y, x + w_word, y + 18], fill=rng.randint(35, 76))
                    x += w_word + rng.randint(14, 28)

        # Footer rule
        draw.rectangle([160, height - 210, width - 160, height - 204], fill=100)
        buf = io.BytesIO()
        img.save(buf, format="JPEG", quality=quality, optimize=False)
        return buf.getvalue()

    # Fallback without Pillow: pure PyMuPDF Pixmap JPEG encoding
    mapped = bytes(202 + (b * 50) // 255 for b in raw_noise)
    pix = fitz.Pixmap(fitz.csGRAY, fitz.IRect(0, 0, width, height), mapped)
    return pix.tobytes("jpeg", jpg_quality=quality)


def calibrate_scan_jpeg_quality(target_bytes_per_page: int) -> int:
    """Deterministically pick a JPEG quality hitting `target_bytes_per_page` on page 0."""
    best_q = 78
    best_err = sys.maxsize
    for q in (66, 70, 74, 78, 82, 85, 88, 91):
        size = len(render_scan_jpeg(0, quality=q))
        err = abs(size - target_bytes_per_page)
        if err < best_err:
            best_err = err
            best_q = q
    # Refine +-2 around best_q
    for q in range(max(55, best_q - 2), min(95, best_q + 3)):
        size = len(render_scan_jpeg(0, quality=q))
        err = abs(size - target_bytes_per_page)
        if err < best_err:
            best_err = err
            best_q = q
    return best_q


def build_synth_toc(num_pages: int = 40) -> list[list[Any]]:
    """Build exact 500 hierarchical TOC bookmarks (10 L1 + 50 L2 + 440 L3)."""
    toc: list[list[Any]] = []
    l1_titles = [
        "1. Scanned MCU Architecture Overview",
        "2. Scanned Memory Map & Bus Matrix",
        "3. Scanned Clocking & Power Domains",
        "4. Scanned Interrupt & DMA Subsystem",
        "5. Scanned CAN-FD & FlexIO Peripherals",
        "6. Scanned Safety & Security Appendix",
        "7. Arch-D Schematic Sheets (Power & Clock)",
        "8. Arch-D Schematic Sheets (MCU Core & IO)",
        "9. Arch-D PCB Floorplan & Bus Routing",
        "10. Arch-D Mechanical Enclosure & Harness",
    ]
    # 10 L1 * 5 L2 = 50 L2; 40 subsections get 9 L3, 10 subsections get 8 L3 -> 440 L3.
    l2_counter = 0
    for c_idx, title in enumerate(l1_titles):
        base_page = 1 + (c_idx * num_pages) // len(l1_titles)
        toc.append([1, title, min(num_pages, base_page)])
        for s_idx in range(1, 6):
            l2_page = min(num_pages, max(1, base_page + (s_idx - 1) // 2))
            toc.append([2, f"{c_idx + 1}.{s_idx} Subsection Block {c_idx + 1}-{s_idx}", l2_page])
            leaf_count = 9 if l2_counter < 40 else 8
            l2_counter += 1
            for k in range(1, leaf_count + 1):
                leaf_page = 1 + ((c_idx * 4 + s_idx + k) % num_pages)
                toc.append(
                    [
                        3,
                        f"{c_idx + 1}.{s_idx}.{k} Register / Net Reference ITEM_{c_idx + 1}_{s_idx}_{k:02d}",
                        leaf_page,
                    ]
                )
    assert len(toc) == 500, f"Expected 500 TOC entries, got {len(toc)}"
    return toc


def generate_synth_50mb_pdf(synth_pdf: Path) -> dict[str, Any]:
    """Generate deterministic ~48-52 MB PDF: 25 scanned pages + 15 Arch-D CAD pages + 500 TOC."""
    import zlib

    synth_pdf.parent.mkdir(parents=True, exist_ok=True)
    tmp_out = synth_pdf.with_suffix(".pdf.tmp")

    # Pre-build the 15 Arch-D CAD streams to know exact compressed CAD contribution.
    cad_streams = [build_cad_vector_stream(i) for i in range(15)]
    cad_compressed_bytes = sum(len(zlib.compress(s, level=6)) for s in cad_streams)

    # Aim for ~50.0 MB final size while keeping each scan page in ~1.50-1.85 MB.
    target_total = 50_000_000
    target_scan_per_page = max(1_520_000, min(1_850_000, (target_total - cad_compressed_bytes - 400_000) // 25))
    scan_quality = calibrate_scan_jpeg_quality(target_scan_per_page)

    doc = fitz.open()
    try:
        # 25 scanned document pages (Letter: 612 x 792 pt, embedded 2400x3200 JPEG + searchable OCR text)
        scan_total_bytes = 0
        for p in range(25):
            page = doc.new_page(width=612.0, height=792.0)
            jpeg_bytes = render_scan_jpeg(p, quality=scan_quality)
            scan_total_bytes += len(jpeg_bytes)
            page.insert_image(page.rect, stream=jpeg_bytes)

            # Invisible OCR-style searchable text layer (render_mode=3) + visible page header
            ocr_lines = [
                f"PDFCRAFT BENCH SCAN PAGE {p + 1:02d} / 40 - S32K3xx Hardware Specification",
                f"Section {1 + p // 5}.{(p % 5) + 1}: CANFD_CTRL Clock Tree RESET_VALUE 0x0000_0001",
                f"Register Base 0x4030_{p * 16:04X} DMA_CH{p % 32} Interrupt Vector NVIC_IRQ_{40 + p}",
                "Verify standby wakeup timing constraint and power sequencing VDD_HV_A < VDD_HV_B.",
            ]
            for line_i, line in enumerate(ocr_lines):
                page.insert_text(
                    fitz.Point(48.0, 56.0 + line_i * 18.0),
                    line,
                    fontsize=10.0,
                    fontname="helv",
                    render_mode=3,
                )

        # 15 dense Arch-D CAD vector pages (2592 x 1728 pt = 36" x 24" landscape)
        for c_idx, vec_bytes in enumerate(cad_streams):
            page = doc.new_page(width=2592.0, height=1728.0)
            # Add searchable CAD title block & zone labels first
            page.insert_text(
                fitz.Point(2086.0, 1520.0),
                f"ARCH-D CAD SHEET {c_idx + 1:02d} / 15 - CAD_REV_D",
                fontsize=18.0,
                fontname="helv",
                color=(0.08, 0.12, 0.22),
            )
            page.insert_text(
                fitz.Point(2086.0, 1555.0),
                f"SUBSYSTEM: CANFD_CTRL CLOCK_TREE BUS_MATRIX_ZONE_{c_idx + 1:02d}",
                fontsize=12.0,
                fontname="helv",
                color=(0.15, 0.18, 0.25),
            )
            page.insert_text(
                fitz.Point(2086.0, 1590.0),
                f"DWG NO: PC-ARCHD-{1001 + c_idx}  SCALE: 1:1  PAGE {26 + c_idx} OF 40",
                fontsize=11.0,
                fontname="helv",
                color=(0.20, 0.22, 0.28),
            )
            for z in range(8):
                page.insert_text(
                    fitz.Point(120.0 + z * 280.0, 90.0),
                    f"ZONE_{chr(65 + z)}{c_idx + 1} NET_CLK_{z} RESET_VALUE",
                    fontsize=9.0,
                    fontname="helv",
                    color=(0.22, 0.25, 0.30),
                )

            existing_contents = page.get_contents()
            vec_xref = doc.get_new_xref()
            doc.update_object(vec_xref, "<<>>")
            doc.update_stream(vec_xref, vec_bytes, compress=True)
            refs = " ".join(f"{xref} 0 R" for xref in ([vec_xref] + list(existing_contents)))
            doc.xref_set_key(page.xref, "Contents", f"[{refs}]")

        doc.set_toc(build_synth_toc(40))
        doc.save(str(tmp_out), deflate=True, garbage=2)
    finally:
        doc.close()

    tmp_out.replace(synth_pdf)
    final_size = synth_pdf.stat().st_size
    return {
        "size_bytes": final_size,
        "size_mb": round(final_size / (1024 * 1024), 2),
        "scan_quality": scan_quality,
        "scan_avg_mb": round((scan_total_bytes / 25) / (1024 * 1024), 2),
        "cad_compressed_mb": round(cad_compressed_bytes / (1024 * 1024), 2),
        "pages": 40,
        "toc_entries": 500,
    }


# ── Subprocess Runner & External RAM Sampler ─────────────────────────────────


if sys.platform == "win32":
    from ctypes import wintypes

    PROCESS_QUERY_INFORMATION = 0x0400
    PROCESS_VM_READ = 0x0010
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.OpenProcess.restype = wintypes.HANDLE
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL

    _psapi = ctypes.WinDLL("psapi", use_last_error=True)
    _psapi.GetProcessMemoryInfo.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(PROCESS_MEMORY_COUNTERS),
        wintypes.DWORD,
    ]
    _psapi.GetProcessMemoryInfo.restype = wintypes.BOOL


class ProcessMemorySampler:
    """External process RSS / Peak RSS sampler (Win32 psapi + Linux /proc fallback)."""

    def __init__(self, pid: int) -> None:
        self.pid = pid
        self._handle: Any = None
        if sys.platform == "win32":
            h = _kernel32.OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, False, pid)
            if not h:
                h = _kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
            self._handle = h

    def sample(self) -> dict[str, Any]:
        if sys.platform == "win32":
            if not self._handle:
                return {"rss_bytes": 0, "peak_rss_bytes": 0, "rss_mb": 0.0, "peak_rss_mb": 0.0}
            pmc = PROCESS_MEMORY_COUNTERS()
            pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
            ok = _psapi.GetProcessMemoryInfo(self._handle, ctypes.byref(pmc), pmc.cb)
            if not ok:
                return {"rss_bytes": 0, "peak_rss_bytes": 0, "rss_mb": 0.0, "peak_rss_mb": 0.0}
            rss = int(pmc.WorkingSetSize)
            peak = int(pmc.PeakWorkingSetSize)
            private_b = int(pmc.PagefileUsage)
            peak_private_b = int(pmc.PeakPagefileUsage)
            return {
                "rss_bytes": rss,
                "peak_rss_bytes": peak,
                "rss_mb": round(rss / (1024 * 1024), 2),
                "peak_rss_mb": round(peak / (1024 * 1024), 2),
                "private_bytes": private_b,
                "peak_private_bytes": peak_private_b,
                "private_mb": round(private_b / (1024 * 1024), 2),
                "peak_private_mb": round(peak_private_b / (1024 * 1024), 2),
            }

        # Linux / POSIX fallback via /proc/<pid>/status
        status_path = Path(f"/proc/{self.pid}/status")
        rss_kb = 0
        hwm_kb = 0
        if status_path.exists():
            try:
                for line in status_path.read_text(encoding="utf-8", errors="ignore").splitlines():
                    if line.startswith("VmRSS:"):
                        rss_kb = int(line.split()[1])
                    elif line.startswith("VmHWM:"):
                        hwm_kb = int(line.split()[1])
            except (OSError, ValueError, IndexError):
                pass
        rss = rss_kb * 1024
        peak = max(hwm_kb, rss_kb) * 1024
        return {
            "rss_bytes": rss,
            "peak_rss_bytes": peak,
            "rss_mb": round(rss / (1024 * 1024), 2),
            "peak_rss_mb": round(peak / (1024 * 1024), 2),
        }

    def close(self) -> None:
        if sys.platform == "win32" and self._handle:
            _kernel32.CloseHandle(self._handle)
            self._handle = None


def run_bench_subprocess(
    name: str,
    cmd: list[str],
    env_extra: dict[str, str] | None = None,
    expect_json: bool = True,
) -> dict[str, Any]:
    """Run a benchmark child process, sampling RAM on `MARK <label>` and parsing `BENCH_JSON:`."""
    env = os.environ.copy()
    if env_extra:
        env.update(env_extra)

    print(f"[{name}] launching: {' '.join(cmd)}")
    t_start = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        bufsize=1,
        env=env,
    )

    stderr_lines: list[str] = []

    def _drain_stderr() -> None:
        assert proc.stderr is not None
        for err_line in proc.stderr:
            stderr_lines.append(err_line.rstrip("\r\n"))

    err_thread = threading.Thread(target=_drain_stderr, daemon=True)
    err_thread.start()

    sampler = ProcessMemorySampler(proc.pid)
    ram_samples: list[dict[str, Any]] = []
    ram_by_mark: dict[str, dict[str, Any]] = {}
    bench_json: dict[str, Any] | None = None
    stdout_logs: list[str] = []

    try:
        assert proc.stdout is not None
        assert proc.stdin is not None
        for raw_line in proc.stdout:
            line = raw_line.rstrip("\r\n")
            if line.startswith("MARK "):
                label = line[5:].strip()
                mem = sampler.sample()
                elapsed_ms = round((time.perf_counter() - t_start) * 1000.0, 2)
                entry = {"label": label, "elapsed_ms": elapsed_ms, **mem}
                ram_samples.append(entry)
                ram_by_mark[label] = entry
                print(
                    f"[{name}] MARK {label}: RSS={mem['rss_mb']:.2f} MiB, "
                    f"Peak={mem['peak_rss_mb']:.2f} MiB (@ {elapsed_ms:.1f} ms)"
                )
                try:
                    proc.stdin.write("GO\n")
                    proc.stdin.flush()
                except (BrokenPipeError, OSError):
                    pass
            elif line.startswith("BENCH_JSON:"):
                payload = line[len("BENCH_JSON:") :].strip()
                bench_json = json.loads(payload)
            else:
                stdout_logs.append(line)
                if line:
                    print(f"[{name}] {line}")

        rc = proc.wait()
        final_mem = sampler.sample()
    finally:
        sampler.close()
        err_thread.join(timeout=5.0)

    wall_ms = round((time.perf_counter() - t_start) * 1000.0, 2)
    if rc != 0:
        err_tail = "\n".join(stderr_lines[-40:])
        raise RuntimeError(
            f"{name} exited with code {rc} after {wall_ms:.1f} ms.\n"
            f"--- stderr ---\n{err_tail}"
        )
    if expect_json and bench_json is None:
        raise RuntimeError(f"{name} exited 0 but emitted no BENCH_JSON:{{...}} line")

    peak_rss_mb = max(
        [final_mem.get("peak_rss_mb", 0.0)] + [s.get("peak_rss_mb", 0.0) for s in ram_samples]
    )
    return {
        "command": cmd,
        "wall_ms": wall_ms,
        "peak_rss_mb": round(peak_rss_mb, 2),
        "final_memory": final_mem,
        "ram_samples": ram_samples,
        "ram_by_mark": ram_by_mark,
        "bench_json": bench_json or {},
        "stderr_lines": stderr_lines,
    }


# ── Fixture Orchestration & Caching ──────────────────────────────────────────


def load_valid_marker(
    fixtures_dir: Path,
    rm_pdf: Path,
    expected_uri: str,
) -> dict[str, Any] | None:
    """Return cached `fixtures_v1.json` dict if all fixtures are present and up to date."""
    marker_path = fixtures_dir / MARKER_FILENAME
    if not marker_path.exists():
        return None
    try:
        marker = json.loads(marker_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None

    if marker.get("version") != FIXTURES_VERSION:
        return None
    if marker.get("review_dir_400_uri") != expected_uri:
        return None
    if marker.get("rm_pdf_size") != rm_pdf.stat().st_size:
        return None

    shell_pdf = fixtures_dir / SHELL_PDF_NAME
    synth_pdf = fixtures_dir / SYNTH_PDF_NAME
    dir_400 = fixtures_dir / REVIEW_DIR_400_NAME
    dir_600 = fixtures_dir / REVIEW_DIR_600_NAME

    if not (shell_pdf.exists() and synth_pdf.exists() and dir_400.is_dir() and dir_600.is_dir()):
        return None
    if len(list(dir_400.glob("*.xml"))) != 6:
        return None
    if len(list(dir_600.glob("*.xml"))) != 10:
        return None
    return marker


def seed_embedded_400_pdf(
    review_bench_exe: Path,
    shell_pdf: Path,
    review_dir_400: Path,
    embedded_pdf: Path,
) -> dict[str, Any]:
    """Generate `S32K3xxRM_400comments_embedded.pdf` by invoking `review_bench --seed-400`."""
    cmd = [
        str(review_bench_exe),
        "--seed-400",
        str(shell_pdf),
        str(review_dir_400),
        str(embedded_pdf),
    ]
    res = run_bench_subprocess("seed-400", cmd, expect_json=False)
    if not embedded_pdf.exists() or embedded_pdf.stat().st_size == 0:
        raise RuntimeError(f"--seed-400 succeeded but did not produce {embedded_pdf}")
    return res


def ensure_fixtures(
    rm_pdf: Path,
    fixtures_dir: Path,
    review_bench_exe: Path | None,
) -> dict[str, Any]:
    """Ensure all benchmark fixtures exist (generating deterministically if cache misses)."""
    if not rm_pdf.exists():
        raise FileNotFoundError(f"Base RM PDF not found: {rm_pdf}")

    fixtures_dir.mkdir(parents=True, exist_ok=True)
    shell_pdf = fixtures_dir / SHELL_PDF_NAME
    embedded_pdf = fixtures_dir / EMBEDDED_PDF_NAME
    synth_pdf = fixtures_dir / SYNTH_PDF_NAME
    dir_400 = fixtures_dir / REVIEW_DIR_400_NAME
    dir_600 = fixtures_dir / REVIEW_DIR_600_NAME
    expected_uri = path_to_file_uri(dir_400)

    marker = load_valid_marker(fixtures_dir, rm_pdf, expected_uri)
    regenerated_base = False

    if marker is not None:
        print(f"[fixtures] cache hit ({fixtures_dir / MARKER_FILENAME})")
    else:
        regenerated_base = True
        t0 = time.perf_counter()
        print(f"[fixtures] generating review_dir_400 (400 items) & review_dir_600 (600 items)...")
        rm_pages, review_counts = generate_review_dirs(rm_pdf, dir_400, dir_600, SHELL_PDF_NAME)

        print(f"[fixtures] injecting Collab.registerReview into {SHELL_PDF_NAME}...")
        uri = inject_shared_review_js(rm_pdf, shell_pdf, dir_400)

        print(f"[fixtures] generating {SYNTH_PDF_NAME} (25 scan + 15 Arch-D CAD + 500 TOC)...")
        synth_info = generate_synth_50mb_pdf(synth_pdf)

        marker = {
            "version": FIXTURES_VERSION,
            "generated_at": dt.datetime.now(dt.timezone.utc).isoformat(),
            "rm_pdf": str(rm_pdf.resolve()),
            "rm_pdf_size": rm_pdf.stat().st_size,
            "rm_pdf_pages": rm_pages,
            "review_id": REVIEW_ID,
            "initiator": INITIATOR_EMAIL,
            "review_dir_400_uri": uri,
            "review_counts": review_counts,
            "synth_info": synth_info,
            "sizes_bytes": {
                "rm_pdf": rm_pdf.stat().st_size,
                SHELL_PDF_NAME: shell_pdf.stat().st_size,
                SYNTH_PDF_NAME: synth_pdf.stat().st_size,
            },
        }
        (fixtures_dir / MARKER_FILENAME).write_text(
            json.dumps(marker, indent=2), encoding="utf-8"
        )
        print(
            f"[fixtures] base fixtures ready in {time.perf_counter() - t0:.2f}s "
            f"(synth={synth_info['size_mb']:.2f} MiB)"
        )

    # Seed S32K3xxRM_400comments_embedded.pdf via review_bench when provided.
    if review_bench_exe is not None and (regenerated_base or not embedded_pdf.exists()):
        if not review_bench_exe.exists():
            raise FileNotFoundError(f"review_bench executable not found: {review_bench_exe}")
        print(f"[fixtures] seeding {EMBEDDED_PDF_NAME} via {review_bench_exe.name} --seed-400...")
        seed_embedded_400_pdf(review_bench_exe, shell_pdf, dir_400, embedded_pdf)
        marker.setdefault("sizes_bytes", {})[EMBEDDED_PDF_NAME] = embedded_pdf.stat().st_size
        (fixtures_dir / MARKER_FILENAME).write_text(json.dumps(marker, indent=2), encoding="utf-8")
    elif not embedded_pdf.exists():
        print(
            f"[fixtures] note: {EMBEDDED_PDF_NAME} not yet seeded "
            "(pass --review-bench <exe> to seed via pdfcraft_engine)"
        )
    else:
        marker.setdefault("sizes_bytes", {})[EMBEDDED_PDF_NAME] = embedded_pdf.stat().st_size

    return marker


# ── Structural & Parity Verification (`--verify`) ────────────────────────────


def verify_review_xml_dir(
    review_dir: Path,
    expected_files: int,
    expected_items: int,
    page_count: int,
) -> dict[str, Any]:
    """Strictly validate all RSS 2.0 + XFDF XML files in a review directory."""
    xml_files = sorted(review_dir.glob("*.xml"))
    if len(xml_files) != expected_files:
        raise AssertionError(
            f"{review_dir}: expected {expected_files} XML files, found {len(xml_files)}"
        )

    all_items: list[tuple[str, str, int, str, str, str]] = []  # uuid, author, page, tag, irt, state
    per_file_counts: dict[str, int] = {}
    distinct_pages: set[int] = set()
    by_uuid: dict[str, tuple[str, int]] = {}

    for xf in xml_files:
        raw_bytes = xf.read_bytes()
        if not raw_bytes.isascii():
            raise AssertionError(f"{xf.name} contains non-ASCII bytes (CJK must be numeric entities)")
        root = ET.fromstring(raw_bytes.decode("ascii"))
        if root.tag != "rss":
            raise AssertionError(f"{xf.name}: root tag is {root.tag!r}, expected 'rss'")
        channel = root.find("channel")
        if channel is None:
            raise AssertionError(f"{xf.name}: missing <channel>")

        items = channel.findall("item")
        per_file_counts[xf.name] = len(items)
        for item in items:
            desc_text = item.findtext("description") or ""
            # Inner XHTML must parse cleanly too
            ET.fromstring(desc_text)
            annot_el = None
            for child in item:
                if child.tag.startswith(f"{{{XFDF_NS}}}"):
                    annot_el = child
                    break
            if annot_el is None:
                raise AssertionError(f"{xf.name}: <item> missing <m:*> XFDF annotation element")
            tag = annot_el.tag.split("}", 1)[1]
            uid = annot_el.attrib.get("name", "")
            page = int(annot_el.attrib["page"])
            if not (0 <= page < page_count):
                raise AssertionError(f"{xf.name}: item {uid} page {page} out of [0, {page_count})")
            author = annot_el.attrib.get("title", "")
            irt = annot_el.attrib.get("inreplyto", "")
            state = annot_el.attrib.get("state", "")
            if not uid or uid in by_uuid:
                raise AssertionError(f"{xf.name}: duplicate or empty uuid {uid!r}")
            by_uuid[uid] = (author, page)
            distinct_pages.add(page)
            all_items.append((uid, author, page, tag, irt, state))

    if len(all_items) != expected_items:
        raise AssertionError(
            f"{review_dir}: expected {expected_items} items, found {len(all_items)}"
        )
    if len(distinct_pages) < min(80, page_count):
        raise AssertionError(
            f"{review_dir}: expected >= 80 distinct pages, got {len(distinct_pages)}"
        )

    for uid, author, page, _tag, irt, state in all_items:
        if irt:
            if irt not in by_uuid:
                raise AssertionError(f"{review_dir}: item {uid} references unknown inreplyto {irt}")
            parent_author, parent_page = by_uuid[irt]
            if parent_page != page:
                raise AssertionError(
                    f"{review_dir}: reply {uid} page {page} != parent {irt} page {parent_page}"
                )
            if not state and parent_author == author:
                raise AssertionError(f"{review_dir}: reply {uid} is not cross-reviewer")

    return {
        "files": len(xml_files),
        "items": len(all_items),
        "distinct_pages": len(distinct_pages),
        "per_file_counts": per_file_counts,
    }


def verify_fixtures(rm_pdf: Path, fixtures_dir: Path) -> dict[str, Any]:
    """Run structural self-checks plus optional `qpdf` / `pdftoppm` external checks."""
    report: dict[str, Any] = {"self_checks": {}, "external_tools": {}}
    shell_pdf = fixtures_dir / SHELL_PDF_NAME
    embedded_pdf = fixtures_dir / EMBEDDED_PDF_NAME
    synth_pdf = fixtures_dir / SYNTH_PDF_NAME
    dir_400 = fixtures_dir / REVIEW_DIR_400_NAME
    dir_600 = fixtures_dir / REVIEW_DIR_600_NAME

    # 1. Verify shell PDF against original RM PDF
    orig_doc = fitz.open(str(rm_pdf))
    shell_doc = fitz.open(str(shell_pdf))
    try:
        orig_pages = len(orig_doc)
        orig_toc = len(orig_doc.get_toc())
        shell_pages = len(shell_doc)
        shell_toc = len(shell_doc.get_toc())
        if shell_pages != orig_pages:
            raise AssertionError(f"shell page count {shell_pages} != original {orig_pages}")
        if shell_toc != orig_toc:
            raise AssertionError(f"shell TOC count {shell_toc} != original {orig_toc}")
        # Touch first, middle, and last page to ensure page tree integrity
        for p_idx in (0, shell_pages // 2, shell_pages - 1):
            r = shell_doc[p_idx].rect
            if r.width <= 0 or r.height <= 0:
                raise AssertionError(f"shell page {p_idx} has invalid rect {r}")

        # Verify /Names /JavaScript contains Collab.registerReview with expected URI
        names_kind, names_val = shell_doc.xref_get_key(shell_doc.pdf_catalog(), "Names")
        if names_kind != "xref":
            raise AssertionError(f"shell /Names expected xref, got {names_kind}")
        names_xref = int(names_val.split()[0])
        js_kind, js_val = shell_doc.xref_get_key(names_xref, "JavaScript")
        if js_kind != "xref":
            raise AssertionError(f"shell /Names/JavaScript missing: {js_kind}")
        js_tree_obj = shell_doc.xref_object(int(js_val.split()[0]))
        expected_uri = path_to_file_uri(dir_400)
        # Read all indirect action objects referenced in /Names array
        action_found = False
        tokens = js_tree_obj.split()
        for token_idx, tok in enumerate(tokens):
            if tok == "R" and token_idx >= 2:
                try:
                    act_xref = int(tokens[token_idx - 2])
                    js_entry_kind, js_entry_val = shell_doc.xref_get_key(act_xref, "JS")
                    act_text = js_entry_val if js_entry_kind == "string" else shell_doc.xref_object(act_xref)
                    if (
                        "Collab.registerReview" in act_text
                        and REVIEW_ID in act_text
                        and INITIATOR_EMAIL in act_text
                        and expected_uri in act_text
                    ):
                        action_found = True
                        break
                except ValueError:
                    continue
        if not action_found:
            raise AssertionError("Collab.registerReview JS action not found or URI mismatch")
        report["self_checks"]["shell_pdf"] = {
            "ok": True,
            "pages": shell_pages,
            "toc_entries": shell_toc,
            "uri": expected_uri,
        }
    finally:
        orig_doc.close()
        shell_doc.close()

    # 2. Verify review_dir_400 and review_dir_600
    v400 = verify_review_xml_dir(dir_400, expected_files=6, expected_items=400, page_count=orig_pages)
    v600 = verify_review_xml_dir(dir_600, expected_files=10, expected_items=600, page_count=orig_pages)
    if v400["per_file_counts"].get("me.reviewer.at.example.com.xml") != 40:
        raise AssertionError("me.reviewer.at.example.com.xml must have 40 items")
    report["self_checks"]["review_dir_400"] = {"ok": True, **v400}
    report["self_checks"]["review_dir_600"] = {"ok": True, **v600}

    # 3. Verify synth_50mb_scan_cad.pdf
    synth_size = synth_pdf.stat().st_size
    synth_mb = synth_size / (1024 * 1024)
    if not (45.0 <= synth_mb <= 55.0):
        raise AssertionError(f"{SYNTH_PDF_NAME} size {synth_mb:.2f} MiB outside 45-55 MiB")
    sdoc = fitz.open(str(synth_pdf))
    try:
        if len(sdoc) != 40:
            raise AssertionError(f"{SYNTH_PDF_NAME}: expected 40 pages, got {len(sdoc)}")
        toc_len = len(sdoc.get_toc())
        if toc_len != 500:
            raise AssertionError(f"{SYNTH_PDF_NAME}: expected 500 TOC entries, got {toc_len}")
        for p in range(25):
            if len(sdoc[p].get_images()) < 1:
                raise AssertionError(f"{SYNTH_PDF_NAME} scan page {p} missing image")
            if "CANFD_CTRL" not in sdoc[p].get_text():
                raise AssertionError(f"{SYNTH_PDF_NAME} scan page {p} missing searchable text")
        cad_drawings_sample = len(sdoc[25].get_drawings())
        if cad_drawings_sample < 15000:
            raise AssertionError(
                f"{SYNTH_PDF_NAME} CAD page 25 has {cad_drawings_sample} paths (< 15,000)"
            )
        for p in range(25, 40):
            if "CAD_REV_D" not in sdoc[p].get_text():
                raise AssertionError(f"{SYNTH_PDF_NAME} CAD page {p} missing searchable text")
        report["self_checks"]["synth_pdf"] = {
            "ok": True,
            "size_mb": round(synth_mb, 2),
            "pages": 40,
            "toc_entries": toc_len,
            "cad_page0_paths": cad_drawings_sample,
        }
    finally:
        sdoc.close()

    # 4. Verify embedded 400-comment PDF if seeded
    if embedded_pdf.exists():
        edoc = fitz.open(str(embedded_pdf))
        try:
            if len(edoc) != orig_pages:
                raise AssertionError(f"embedded PDF pages {len(edoc)} != {orig_pages}")
            annot_total = sum(sum(1 for _ in edoc[p].annots() or []) for p in range(len(edoc)))
            report["self_checks"]["embedded_400_pdf"] = {
                "ok": annot_total >= 400,
                "pages": len(edoc),
                "total_annots": annot_total,
            }
            if annot_total < 400:
                raise AssertionError(f"embedded PDF has only {annot_total} annotations (< 400)")
        finally:
            edoc.close()

    # 5. Optional external tools: qpdf & pdftoppm
    qpdf_exe = shutil.which("qpdf")
    if qpdf_exe:
        qpdf_results: dict[str, Any] = {}
        targets = [shell_pdf, synth_pdf] + ([embedded_pdf] if embedded_pdf.exists() else [])
        for target in targets:
            res = subprocess.run(
                [qpdf_exe, "--check", str(target)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            # qpdf returns 0 (clean) or 3 (warnings only); 2 is error.
            qpdf_results[target.name] = {
                "returncode": res.returncode,
                "ok": res.returncode in (0, 3),
            }
            if res.returncode not in (0, 3):
                raise AssertionError(f"qpdf --check failed for {target.name}:\n{res.stderr}")
        report["external_tools"]["qpdf"] = qpdf_results
    else:
        report["external_tools"]["qpdf"] = "skipped (not on PATH)"

    pdftoppm_exe = shutil.which("pdftoppm")
    if pdftoppm_exe:
        with tempfile.TemporaryDirectory(prefix="pdfcraft_verify_") as tmpd:
            out_prefix = Path(tmpd) / "page"
            res = subprocess.run(
                [pdftoppm_exe, "-png", "-r", "72", "-f", "1", "-l", "1", str(synth_pdf), str(out_prefix)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
            )
            pngs = list(Path(tmpd).glob("page*.png"))
            ok = res.returncode == 0 and bool(pngs) and pngs[0].stat().st_size > 0
            report["external_tools"]["pdftoppm"] = {"ok": ok, "returncode": res.returncode}
            if not ok:
                raise AssertionError(f"pdftoppm failed on {SYNTH_PDF_NAME}: {res.stderr}")
    else:
        report["external_tools"]["pdftoppm"] = "skipped (not on PATH)"

    print("[verify] all structural checks PASSED")
    return report


# ── Report Aggregation & BEFORE vs AFTER Comparison ──────────────────────────


def flatten_numeric_metrics(obj: Any, prefix: str = "") -> dict[str, float]:
    """Flatten nested JSON dicts into dotted `key -> float` numeric entries."""
    out: dict[str, float] = {}
    if isinstance(obj, dict):
        for k, v in obj.items():
            key = f"{prefix}.{k}" if prefix else str(k)
            if isinstance(v, bool):
                continue
            if isinstance(v, (int, float)) and math.isfinite(v):
                out[key] = float(v)
            elif isinstance(v, dict):
                out.update(flatten_numeric_metrics(v, key))
    return out


def extract_combined_metrics(
    review_res: dict[str, Any] | None,
    ui_res: dict[str, Any] | None,
) -> dict[str, float]:
    """Build a unified flat `metric_name -> float` map covering M1-M7 timings and RAM marks."""
    metrics: dict[str, float] = {}

    if review_res:
        bj = review_res.get("bench_json", {})
        source = bj.get("metrics", bj) if isinstance(bj, dict) else {}
        for k, v in flatten_numeric_metrics(source).items():
            metrics[k] = v
        for label, sample in review_res.get("ram_by_mark", {}).items():
            metrics[f"ram.review.{label}.rss_mb"] = float(sample["rss_mb"])
            metrics[f"ram.review.{label}.peak_rss_mb"] = float(sample["peak_rss_mb"])
        metrics["ram.review.overall_peak_rss_mb"] = float(review_res.get("peak_rss_mb", 0.0))

    if ui_res:
        bj = ui_res.get("bench_json", {})
        source = bj.get("metrics", bj) if isinstance(bj, dict) else {}
        for k, v in flatten_numeric_metrics(source).items():
            key = k if k.startswith("ui.") else f"ui.{k}"
            metrics[key] = v
        for label, sample in ui_res.get("ram_by_mark", {}).items():
            metrics[f"ram.ui.{label}.rss_mb"] = float(sample["rss_mb"])
            metrics[f"ram.ui.{label}.peak_rss_mb"] = float(sample["peak_rss_mb"])
        metrics["ram.ui.overall_peak_rss_mb"] = float(ui_res.get("peak_rss_mb", 0.0))

    return metrics


def format_metric_value(key: str, val: float) -> str:
    low = key.lower()
    if low.endswith("_ms") or ".ms" in low:
        return f"{val:.2f} ms"
    if low.endswith("_us"):
        return f"{val:.1f} us"
    if low.endswith("_kb"):
        return f"{val:.1f} KiB"
    if low.endswith("_mb") or "rss_mb" in low:
        return f"{val:.2f} MiB"
    if low.endswith("_bytes"):
        return f"{val / (1024 * 1024):.2f} MiB"
    if low.endswith("_fps"):
        return f"{val:.1f} fps"
    if val.is_integer():
        return f"{int(val)}"
    return f"{val:.3f}"


def is_comparison_metric(key: str) -> bool:
    """Keep latency, file-growth, and RAM rows in the BEFORE vs AFTER table (skip static counts)."""
    low = key.lower()
    if low.startswith("ui.review_pdf.scenarios.") or low.startswith("ui.review_pdf.overall"):
        # Top-level `ui.scenarios.*` and `ui.overall.*` already mirror `review_pdf`.
        return False
    if low.endswith((".min_ms", ".total_ms", ".mean_ms")):
        return False
    if low.startswith("ram.") and low.endswith(".peak_rss_mb"):
        return False
    return low.endswith(("_ms", "_us", "_kb", "_mb")) or "rss_mb" in low


def metric_sort_key(key: str) -> tuple[int, str]:
    low = key.lower()
    if low.startswith(("open_", "m1")):
        return (1, key)
    if low.startswith(("render_", "m2")):
        return (2, key)
    if low.startswith(("ui.", "m3")):
        return (3, key)
    if low.startswith(("comment_crud", "m4")):
        return (4, key)
    if low.startswith(("save_5x", "m5")):
        return (5, key)
    if low.startswith(("shared_review", "m6")):
        return (6, key)
    if low.startswith(("text_search", "m7")):
        return (7, key)
    if low.startswith("ram."):
        return (8, key)
    return (9, key)


def render_comparison_table(
    baseline_data: dict[str, Any],
    current_data: dict[str, Any],
    current_phase: str,
) -> str:
    """Render a Markdown BEFORE (baseline) vs AFTER (current) table with `baseline / current` ratios."""
    base_metrics: dict[str, float] = baseline_data.get("metrics", {})
    curr_metrics: dict[str, float] = current_data.get("metrics", {})
    all_keys = sorted(
        (k for k in (set(base_metrics) | set(curr_metrics)) if is_comparison_metric(k)),
        key=metric_sort_key,
    )

    lines = [
        f"## Benchmark Comparison: `baseline` vs `{current_phase}`",
        "",
        f"| Metric | Baseline | {current_phase} | Speedup (base / curr) |",
        "| :--- | ---: | ---: | ---: |",
    ]
    for key in all_keys:
        b_val = base_metrics.get(key)
        c_val = curr_metrics.get(key)
        b_str = format_metric_value(key, b_val) if b_val is not None else "—"
        c_str = format_metric_value(key, c_val) if c_val is not None else "—"
        if b_val is not None and c_val is not None:
            if c_val > 0.0:
                ratio = b_val / c_val
                ratio_str = f"**{ratio:.2f}x**" if ratio >= 1.1 else f"{ratio:.2f}x"
            elif b_val == 0.0:
                ratio_str = "1.00x"
            else:
                ratio_str = "inf"
        else:
            ratio_str = "n/a"
        lines.append(f"| `{key}` | {b_str} | {c_str} | {ratio_str} |")
    return "\n".join(lines)


# ── CLI Entry Point ──────────────────────────────────────────────────────────


def default_exe_path(name: str) -> Path:
    suffix = ".exe" if sys.platform == "win32" else ""
    return Path("target") / "release" / "examples" / f"{name}{suffix}"


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="pdfcraft Phase 0 fixture generator, RAM sampler, and benchmark comparator."
    )
    parser.add_argument("--phase", default="baseline", help="Phase name for output JSON (default: baseline)")
    parser.add_argument("--rm-pdf", default=DEFAULT_RM_PDF, help="Path to S32K3xxRM.pdf reference manual")
    parser.add_argument(
        "--fixtures-dir",
        default=str(DEFAULT_FIXTURES_DIR),
        help="Directory for cached benchmark fixtures (default: target/bench-fixtures)",
    )
    parser.add_argument(
        "--out-dir",
        default=str(DEFAULT_OUT_DIR),
        help="Directory for output benchmark JSON reports (default: target/bench)",
    )
    parser.add_argument(
        "--review-bench",
        default=None,
        help="Path to built review_bench executable (auto-detects target/release/examples/review_bench[.exe])",
    )
    parser.add_argument(
        "--ui-bench",
        default=None,
        help="Path to built ui_bench executable (auto-detects target/release/examples/ui_bench[.exe])",
    )
    parser.add_argument(
        "--fixtures-only",
        action="store_true",
        help="Only generate/verify fixtures and exit 0",
    )
    parser.add_argument(
        "--skip-ui",
        action="store_true",
        help="Run only review_bench and skip ui_bench",
    )
    parser.add_argument(
        "--verify",
        action="store_true",
        help="Run structural self-checks and optional qpdf/pdftoppm checks on generated fixtures",
    )
    return parser


def resolve_bench_binary(explicit: str | None, default_name: str) -> Path | None:
    if explicit:
        return Path(explicit).resolve()
    candidate = default_exe_path(default_name)
    return candidate.resolve() if candidate.exists() else None


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    rm_pdf = Path(args.rm_pdf).resolve()
    fixtures_dir = Path(args.fixtures_dir).resolve()
    out_dir = Path(args.out_dir).resolve()

    review_bench_exe = resolve_bench_binary(args.review_bench, "review_bench")
    ui_bench_exe = None if args.skip_ui else resolve_bench_binary(args.ui_bench, "ui_bench")

    marker = ensure_fixtures(rm_pdf, fixtures_dir, review_bench_exe)

    verify_report: dict[str, Any] | None = None
    if args.verify:
        verify_report = verify_fixtures(rm_pdf, fixtures_dir)

    if args.fixtures_only:
        print(f"[done] fixtures ready in {fixtures_dir}")
        return 0

    if review_bench_exe is None or not review_bench_exe.exists():
        print(
            "ERROR: --review-bench executable not found. "
            "Build `review_bench` or pass --review-bench <path> (or use --fixtures-only).",
            file=sys.stderr,
        )
        return 2

    shell_pdf = fixtures_dir / SHELL_PDF_NAME
    embedded_pdf = fixtures_dir / EMBEDDED_PDF_NAME
    synth_pdf = fixtures_dir / SYNTH_PDF_NAME
    dir_400 = fixtures_dir / REVIEW_DIR_400_NAME
    dir_600 = fixtures_dir / REVIEW_DIR_600_NAME

    shared_env = {
        "PDFCRAFT_BENCH_PHASE": args.phase,
        "PDFCRAFT_BENCH_RM_PDF": str(rm_pdf),
        "PDFCRAFT_BENCH_FIXTURES_DIR": str(fixtures_dir),
        "PDFCRAFT_BENCH_SHELL_PDF": str(shell_pdf),
        "PDFCRAFT_BENCH_EMBEDDED_PDF": str(embedded_pdf),
        "PDFCRAFT_BENCH_SYNTH_PDF": str(synth_pdf),
        "PDFCRAFT_BENCH_REVIEW_DIR_400": str(dir_400),
        "PDFCRAFT_BENCH_REVIEW_DIR_600": str(dir_600),
        "PDFCRAFT_BENCH_OUT_DIR": str(out_dir),
    }

    review_cmd = [
        str(review_bench_exe),
        "--rm-pdf",
        str(rm_pdf),
        "--review-pdf",
        str(embedded_pdf),
        "--review-dir-600",
        str(dir_600),
        "--scan-pdf",
        str(synth_pdf),
        "--barriers",
    ]
    review_result = run_bench_subprocess("review_bench", review_cmd, env_extra=shared_env)

    ui_result: dict[str, Any] | None = None
    if not args.skip_ui:
        if ui_bench_exe is None or not ui_bench_exe.exists():
            print(
                "[ui_bench] WARNING: ui_bench executable not found; skipping UI benchmark "
                "(pass --ui-bench <path> or --skip-ui).",
                file=sys.stderr,
            )
        else:
            ui_cmd = [
                str(ui_bench_exe),
                "--review-pdf",
                str(embedded_pdf),
                "--rm-pdf",
                str(rm_pdf),
                "--barriers",
            ]
            ui_result = run_bench_subprocess("ui_bench", ui_cmd, env_extra=shared_env)

    combined_metrics = extract_combined_metrics(review_result, ui_result)
    out_dir.mkdir(parents=True, exist_ok=True)
    report_payload: dict[str, Any] = {
        "schema_version": 1,
        "phase": args.phase,
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "platform": sys.platform,
        "fixtures": {
            "dir": str(fixtures_dir),
            "version": marker.get("version"),
            "sizes_bytes": marker.get("sizes_bytes", {}),
            "review_counts": marker.get("review_counts", {}),
            "synth_info": marker.get("synth_info", {}),
        },
        "metrics": combined_metrics,
        "ram_samples": {
            "review_bench": review_result["ram_samples"],
            "ui_bench": ui_result["ram_samples"] if ui_result else [],
        },
        "review_bench": review_result,
        "ui_bench": ui_result,
        "verify": verify_report,
    }

    out_path = out_dir / f"{args.phase}.json"
    out_path.write_text(json.dumps(report_payload, indent=2), encoding="utf-8")
    print(f"[report] saved {out_path}")

    baseline_path = out_dir / "baseline.json"
    if args.phase != "baseline" and baseline_path.exists():
        baseline_data = json.loads(baseline_path.read_text(encoding="utf-8"))
        table = render_comparison_table(baseline_data, report_payload, args.phase)
        print("\n" + table + "\n")
    else:
        print(f"\n### Phase `{args.phase}` Metrics Summary")
        for key in sorted((k for k in combined_metrics if is_comparison_metric(k)), key=metric_sort_key):
            print(f"  - {key}: {format_metric_value(key, combined_metrics[key])}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
