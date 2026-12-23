/// `SegmentHeap` (Windows 10 2004 and later; earlier versions ignore it) returns freed memory sooner than the default
/// heap: about 20 MB less after scrolling a long manual.
pub(crate) const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#;

#[cfg(test)]
mod tests {
    use super::WINDOWS_MANIFEST;

    #[test]
    fn declares_per_monitor_v2_with_per_monitor_fallback() {
        assert!(
            WINDOWS_MANIFEST
                .contains("<dpiAwareness xmlns=\"http://schemas.microsoft.com/SMI/2016/WindowsSettings\">PerMonitorV2, PerMonitor</dpiAwareness>")
        );
    }

    #[test]
    fn legacy_declaration_is_per_monitor_aware() {
        assert!(WINDOWS_MANIFEST.contains("<dpiAware xmlns=\"http://schemas.microsoft.com/SMI/2005/WindowsSettings\">true/pm</dpiAware>"));
    }

    #[test]
    fn declares_the_segment_heap() {
        assert!(WINDOWS_MANIFEST.contains("<heapType xmlns=\"http://schemas.microsoft.com/SMI/2020/WindowsSettings\">SegmentHeap</heapType>"));
    }

    #[test]
    fn windows_resource_build_script_embeds_this_manifest() {
        let build_script = include_str!("../build.rs");
        assert!(build_script.contains("set_manifest(windows_manifest::WINDOWS_MANIFEST)"));
    }
}
