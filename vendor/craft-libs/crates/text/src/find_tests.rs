//! Find patterns, replacements and the matches across pages.
// Unwrapping, expecting and panicking on failure is fine in tests, unlike in shipped code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::find::{FindError, FindMatch, FindMatches, FindOptions, FindPattern, PARAGRAPH_MARK, PageMatches};
use craft_ui::testing::trial;

fn span(start: usize, end: usize) -> std::ops::Range<usize> {
    start..end
}

#[expect(clippy::unwrap_used, reason = "a test pattern that does not compile fails the test")]
fn compile(query: &str, options: FindOptions) -> FindPattern {
    let compiled = FindPattern::compile(query, &options);
    assert!(compiled.is_ok(), "{query:?} does not compile: {compiled:?}");
    compiled.ok().unwrap()
}

// ^p matches a paragraph mark and makes the pattern span paragraphs; <(c?t)> with wildcards finds "cat" and "cut" as whole words; an unclosed [ is a Wildcards error.
#[trial]
fn word_codes_and_wildcards_compile() {
    let paragraph = compile("a^pb", FindOptions::default());
    assert!(paragraph.spans_paragraphs());
    assert_eq!(paragraph.find_all(&format!("xa{PARAGRAPH_MARK}b"), 10), [span(1, 4)]);

    let wild = FindOptions { wildcards: true, ..Default::default() };
    let pattern = compile("<(c?t)>", wild);
    assert_eq!(pattern.find_all("cat cut cart concat", 10), [0..3, 4..7]);

    assert!(matches!(FindPattern::compile("a[b", &wild), Err(FindError::Wildcards(_))));
    assert!(matches!(FindPattern::compile("(", &FindOptions { regex: true, ..Default::default() }), Err(FindError::Regex(_))));
    assert_eq!(FindPattern::compile(&"a".repeat(2000), &FindOptions::default()).unwrap_err(), FindError::TooLong);
}

// A page with more matches than the limit keeps `limit` of them and says so; setting the page again
// without the signal clears it.

// A pattern lists its named groups with their numbers; the lookup resolves `${name}` in a replacement.

fn synthetic_page_ranges(count: usize, reversed: bool) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<_> = (0..count).map(|k| (k * 10)..(k * 10 + 4)).collect();
    if reversed {
        ranges.reverse();
    }
    ranges
}

fn build_large_matches_out_of_order(pages: usize, per_page: usize, start_page: usize) -> FindMatches {
    let mut found = FindMatches::new(start_page);
    let split = pages / 2;
    for i in 0..split {
        let page = (i * 1_009) % pages;
        found.set_page(page, synthetic_page_ranges(per_page, page.is_multiple_of(17)));
    }
    let mut chunk = Vec::with_capacity(64);
    for i in split..pages {
        let page = (i * 1_009) % pages;
        chunk.push((page, PageMatches::from(synthetic_page_ranges(per_page, page.is_multiple_of(17)))));
        if chunk.len() == 64 {
            found.set_pages_batch(std::mem::take(&mut chunk));
        }
    }
    if !chunk.is_empty() {
        found.set_pages_batch(chunk);
    }
    found
}

#[trial]
fn btreemap_find_matches_3471_pages_out_of_order_parity() {
    const PAGES: usize = 3_471;
    const PER_PAGE: usize = 10;
    const START: usize = 1_735;

    let found = build_large_matches_out_of_order(PAGES, PER_PAGE, START);
    assert_eq!(found.len(), PAGES * PER_PAGE);
    assert!(!found.is_empty());
    assert_eq!(found.from(), Some(START));
    assert_eq!(found.current(), Some(START * PER_PAGE));
    assert_eq!(found.current_match(), Some(&FindMatch { page: START, range: 0..4 }));

    for page in [0, 1, 17, START, PAGES - 1] {
        let slice = found.page_matches(page);
        assert_eq!(slice.len(), PER_PAGE);
        assert_eq!(slice[0], FindMatch { page, range: 0..4 });
        assert_eq!(slice[PER_PAGE - 1], FindMatch { page, range: 90..94 });
    }
    assert!(found.page_matches(PAGES).is_empty());

    assert_eq!(found.first_at_or_after(0), Some(0));
    assert_eq!(found.first_at_or_after(START), Some(START * PER_PAGE));
    assert_eq!(found.first_at_or_after(PAGES - 1), Some((PAGES - 1) * PER_PAGE));
    assert_eq!(found.first_at_or_after(PAGES), Some(0));

    let from_iter: Vec<FindMatch> = found.pages_with_matches().flat_map(|(_, ms)| ms.iter().cloned()).collect();
    assert_eq!(from_iter.len(), PAGES * PER_PAGE);
    assert_eq!(found.matches(), from_iter.as_slice());
    assert_eq!(found.matches()[START * PER_PAGE], FindMatch { page: START, range: 0..4 });

    // `PartialEq` ignores the lazily populated flat cache.
    let cloned = found.clone();
    assert_eq!(found, cloned);
}

#[trial]
fn btreemap_find_matches_step_pick_and_limit_at_scale() {
    const PAGES: usize = 3_471;
    const PER_PAGE: usize = 10;
    const START: usize = 1_735;

    let mut found = build_large_matches_out_of_order(PAGES, PER_PAGE, START);

    // Step across page boundary START -> START + 1, then step back across START -> START - 1.
    for offset in 1..=PER_PAGE {
        let expected_page = START + offset / PER_PAGE;
        let expected_idx = offset % PER_PAGE;
        let stepped = found.step(false).cloned();
        assert_eq!(stepped, Some(FindMatch { page: expected_page, range: (expected_idx * 10)..(expected_idx * 10 + 4) }));
        assert_eq!(found.current(), Some(START * PER_PAGE + offset));
    }
    assert_eq!(found.from(), None);

    for step_back in 1..=(PER_PAGE + 1) {
        let ord = START * PER_PAGE + PER_PAGE - step_back;
        let expected_page = ord / PER_PAGE;
        let expected_idx = ord % PER_PAGE;
        let stepped = found.step(true).cloned();
        assert_eq!(stepped, Some(FindMatch { page: expected_page, range: (expected_idx * 10)..(expected_idx * 10 + 4) }));
        assert_eq!(found.current(), Some(ord));
    }

    // Wrap backward from 0 to last match and forward back to 0.
    found.pick(0);
    assert_eq!(found.current(), Some(0));
    assert_eq!(found.step(true), Some(&FindMatch { page: PAGES - 1, range: 90..94 }));
    assert_eq!(found.current(), Some(PAGES * PER_PAGE - 1));
    assert_eq!(found.step(false), Some(&FindMatch { page: 0, range: 0..4 }));
    assert_eq!(found.current(), Some(0));

    // Pick deep into the document, then remove and re-add an earlier page: identity holds, ordinal shifts.
    found.pick(25_003);
    assert_eq!(found.current_match(), Some(&FindMatch { page: 2_500, range: 30..34 }));
    assert!(!found.set_page(10, Vec::new()));
    assert_eq!(found.len(), PAGES * PER_PAGE - PER_PAGE);
    assert_eq!(found.current_match(), Some(&FindMatch { page: 2_500, range: 30..34 }));
    assert_eq!(found.current(), Some(24_993));
    assert!(!found.set_page(10, synthetic_page_ranges(PER_PAGE, false)));
    assert_eq!(found.current(), Some(25_003));

    // Limit flag set and cleared on a page.
    assert!(!found.limit_reached());
    assert!(!found.set_page(42, PageMatches { ranges: vec![0..4], limit_reached: true }));
    assert!(found.limit_reached());
    assert!(!found.set_page(42, vec![0..4]));
    assert!(!found.limit_reached());
}
