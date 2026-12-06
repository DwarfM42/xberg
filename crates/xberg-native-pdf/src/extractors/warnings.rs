//! Structured warning surface.
//!
//! `PdfDocument::flatten_warnings()` returns the warnings raised since
//! the document was opened, as a list of structured `Warning` records.
//! Callers who want diagnostics as data (rather than stderr text from
//! `tracing::warn!`) opt in to this surface. The existing `tracing::warn!`
//! calls continue to fire so the `setup_logging(level="WARNING")`
//! shape keeps working.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// A single structured warning raised during PDF processing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Warning {
    /// The category — used by callers to filter.
    pub category: WarningCategory,
    /// The page index the warning was raised on, if any. `None` means
    /// the warning is document-scoped (xref recovery, trailer parse,
    /// etc.).
    pub page: Option<usize>,
    /// Free-form message. Matches the `tracing::warn!` strings to
    /// preserve grep-ability for users transitioning off the stderr
    /// noise.
    pub message: String,
    /// PDF spec section the warning references, when applicable.
    /// E.g. "7.3.8.1" for the stream-keyword newline violation.
    pub spec_section: Option<&'static str>,
}

/// Coarse-grained category for filtering. Each maps to a target in
/// `tracing::warn!` calls — `xberg_native_pdf::parser`, `xberg_native_pdf::fonts`,
/// `xberg_native_pdf::content`, etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WarningCategory {
    /// PDF spec violations during xref / stream / content-stream parsing.
    /// E.g. "SPEC VIOLATION: No newline after stream keyword".
    SpecViolation,
    /// Font has no `ToUnicode` entry; falling back to AGL / CID-as-
    /// Unicode chain.
    ToUnicodeMissing,
    /// Xref table corrupt; reconstructing from `obj`/`endobj` scan.
    XrefRecovery,
    /// Content stream exceeded `MAX_OPERATORS` cap; truncating.
    OperatorCapExceeded,
    /// Type 3 font detected — may require special glyph name mapping.
    Type3Font,
    /// Unexpected EOF while reading an object header / body.
    EofPremature,
    /// Encryption / decryption related warning.
    Encryption,
    /// Other font warnings (DescendantFonts inline-dict fallback, etc.).
    Font,
    /// Layout / reading-order warnings.
    Layout,
    /// A glyph produced no rendered output while the cursor still advanced,
    /// so the page renders with an invisible gap.
    GlyphDropped,
    /// A `/JPXDecode` image dictionary's `/Width` or `/Height` disagreed with its codestream's
    /// `SIZ` marker segment; the codestream's size was used (GH#1900).
    JpxSizeMismatch,
    /// A content stream stopped after the fixed run of consecutive parse errors with
    /// input left unparsed.
    ContentErrorLimit,
    /// A path-only content stream (read for table detection) stopped at the operator cap.
    GraphicsOperatorCapExceeded,
    /// A Form XObject was not entered because of the nesting depth limit.
    FormDepthLimit,
    /// A Form XObject was not entered because of the per-page form decode limit.
    FormWorkLimit,
    /// Spatial table detection skipped a page with too many ruling edges.
    TableEdgeLimit,
}

impl WarningCategory {
    /// Stable kebab-case string for cross-binding consumption.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SpecViolation => "spec_violation",
            Self::ToUnicodeMissing => "to_unicode_missing",
            Self::XrefRecovery => "xref_recovery",
            Self::OperatorCapExceeded => "operator_cap_exceeded",
            Self::Type3Font => "type3_font",
            Self::EofPremature => "eof_premature",
            Self::Encryption => "encryption",
            Self::Font => "font",
            Self::Layout => "layout",
            Self::GlyphDropped => "glyph_dropped",
            Self::JpxSizeMismatch => "jpx_size_mismatch",
            Self::ContentErrorLimit => "content_error_limit",
            Self::GraphicsOperatorCapExceeded => "graphics_operator_cap_exceeded",
            Self::FormDepthLimit => "form_depth_limit",
            Self::FormWorkLimit => "form_work_limit",
            Self::TableEdgeLimit => "table_edge_limit",
        }
    }
}

/// Thread-safe sink for warnings raised during a single `PdfDocument`
/// lifetime. Backed by a `Mutex<Vec<Warning>>` so multi-threaded usage
/// (e.g. parallel-page extraction) doesn't lose warnings to a data race.
///
/// One sink per document. The document holds it in an `Arc` so worker
/// threads can clone it.
#[derive(Debug, Default)]
pub struct WarningSink {
    warnings: Mutex<Vec<Warning>>,
}

/// global process-wide structured-warning sink for
/// the seven highest-frequency `tracing::warn!` sites that live in free
/// functions (where `&PdfDocument` is not available to push to a
/// per-document sink). Sites currently routed through this global
/// sink:
///
/// - `src/parser.rs::read_stream_data` (SPEC VIOLATION / Stream
///   /Length mismatch)
/// - `src/content/parser.rs::*` (operator-cap exceeded)
/// - `src/fonts/font_dict.rs::*` (Type0 ToUnicode missing, Type 3
///   font detected)
///
/// Callers retrieve via [`drain_global_warnings`] OR through
/// `PdfDocument::flatten_warnings()` which merges global +
/// per-document warnings.
///
/// Process-wide scope means warnings from concurrent extractions on
/// different `PdfDocument` instances appear together in the snapshot.
/// For per-document isolation, use the per-document sink directly
/// via `PdfDocument::push_structured_warning`.
static GLOBAL_WARNING_SINK: Mutex<Vec<Warning>> = Mutex::new(Vec::new());

std::thread_local! {
    // Per-thread capture opened by `capture_warnings`; one entry per (category, page). ~keep
    static CAPTURED: std::cell::RefCell<Option<std::collections::BTreeMap<(&'static str, Option<usize>), Warning>>> =
        const { std::cell::RefCell::new(None) };
}

/// Push a structured warning into the process-wide sink. Called by
/// free-function log sites that can't access a `&PdfDocument`.
///
/// Inside [`capture_warnings`] on this thread a fixed-limit warning goes to that capture instead,
/// so one document's limits are never attributed to another extraction.
pub fn push_global_warning(warning: Warning) {
    use WarningCategory as W;
    let limit = matches!(
        warning.category,
        W::OperatorCapExceeded
            | W::ContentErrorLimit
            | W::GraphicsOperatorCapExceeded
            | W::FormDepthLimit
            | W::FormWorkLimit
            | W::TableEdgeLimit
    );
    let captured = CAPTURED.with(|captured| match captured.borrow_mut().as_mut() {
        Some(map) if limit => {
            map.entry((warning.category.as_str(), warning.page)).or_insert_with(|| warning.clone());
            true
        }
        _ => false,
    });
    if captured {
        return;
    }
    if let Ok(mut v) = GLOBAL_WARNING_SINK.lock() {
        v.push(warning);
    }
}

/// Run `f` and return the fixed-limit warnings it raised on this thread, one per
/// (category, page), instead of sending them to the process-wide sink.
pub fn capture_warnings<T>(f: impl FnOnce() -> T) -> (T, Vec<Warning>) {
    struct Restore(Option<std::collections::BTreeMap<(&'static str, Option<usize>), Warning>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAPTURED.with(|captured| *captured.borrow_mut() = self.0.take());
        }
    }
    let restore = Restore(CAPTURED.with(|captured| captured.borrow_mut().replace(Default::default())));
    let value = f();
    let captured = CAPTURED.with(|captured| captured.borrow_mut().take()).unwrap_or_default();
    drop(restore);
    (value, captured.into_values().collect())
}

/// Drain the process-wide structured-warning sink, returning a snapshot
/// and clearing the underlying storage. Used by
/// `PdfDocument::flatten_warnings` to surface free-function warnings
/// alongside per-document ones.
pub fn drain_global_warnings() -> Vec<Warning> {
    GLOBAL_WARNING_SINK
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// Snapshot the global sink without draining (for tests / observability).
pub fn snapshot_global_warnings() -> Vec<Warning> {
    GLOBAL_WARNING_SINK.lock().map(|v| v.clone()).unwrap_or_default()
}

impl WarningSink {
    /// Create an empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a new warning. Inexpensive — no `log` macro fired here; the
    /// existing `tracing::warn!` sites continue to fire on their own. Use
    /// `push_with_log` from the migrated call sites to emit both.
    pub fn push(&self, warning: Warning) {
        if let Ok(mut v) = self.warnings.lock() {
            v.push(warning);
        }
        // If the mutex was poisoned, silently drop — better than panic. ~keep
    }

    /// Snapshot of all warnings raised so far. Returns owned clones so
    /// the caller can keep them past the document's lifetime.
    pub fn snapshot(&self) -> Vec<Warning> {
        self.warnings.lock().map(|v| v.clone()).unwrap_or_default()
    }

    /// Total warning count.
    pub fn len(&self) -> usize {
        self.warnings.lock().map(|v| v.len()).unwrap_or(0)
    }

    /// True if no warnings have been raised.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clear all warnings. Used by `PdfDocument::reset_warnings()` for
    /// callers who want to track per-operation warnings.
    pub fn clear(&self) {
        if let Ok(mut v) = self.warnings.lock() {
            v.clear();
        }
    }

    /// Push multiple warnings at once. Used by callers that merge a
    /// drained external sink (e.g. the process-wide global sink) into
    /// the per-document sink under a single lock acquisition.
    pub fn extend(&self, warnings: impl IntoIterator<Item = Warning>) {
        if let Ok(mut v) = self.warnings.lock() {
            v.extend(warnings);
        }
    }

    /// Drain and return all accumulated warnings.
    pub fn take(&self) -> Vec<Warning> {
        match self.warnings.lock() {
            Ok(mut v) => std::mem::take(&mut *v),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_warnings_stay_with_their_extraction_and_record_unparsed_tails_only() {
        let cap = |category| Warning { category, page: Some(2), message: String::new(), spec_section: None };
        let ((), captured) = capture_warnings(|| {
            push_global_warning(cap(WarningCategory::TableEdgeLimit));
            push_global_warning(cap(WarningCategory::TableEdgeLimit));
            // Whitespace and comments after the last operator leave nothing out.
            assert!(crate::content::parser::parse_content_stream(b"0 0 m % tail\n  ").is_ok());
        });
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].category, WarningCategory::TableEdgeLimit);
        assert_eq!(captured[0].page, Some(2));
        assert!(capture_warnings(|| ()).1.is_empty());
    }

    #[test]
    fn sink_starts_empty() {
        let sink = WarningSink::new();
        assert!(sink.is_empty());
        assert_eq!(sink.len(), 0);
        assert_eq!(sink.snapshot().len(), 0);
    }

    #[test]
    fn push_and_snapshot() {
        let sink = WarningSink::new();
        sink.push(Warning {
            category: WarningCategory::ToUnicodeMissing,
            page: Some(0),
            message: "Type0 font 'X' has no ToUnicode entry!".into(),
            spec_section: Some("9.10.2"),
        });
        assert_eq!(sink.len(), 1);
        let snap = sink.snapshot();
        assert_eq!(snap[0].category, WarningCategory::ToUnicodeMissing);
        assert_eq!(snap[0].page, Some(0));
        assert!(snap[0].message.contains("ToUnicode"));
    }

    #[test]
    fn category_as_str_stable() {
        assert_eq!(WarningCategory::SpecViolation.as_str(), "spec_violation");
        assert_eq!(WarningCategory::ToUnicodeMissing.as_str(), "to_unicode_missing");
        assert_eq!(WarningCategory::OperatorCapExceeded.as_str(), "operator_cap_exceeded");
    }

    #[test]
    fn clear_resets() {
        let sink = WarningSink::new();
        sink.push(Warning {
            category: WarningCategory::SpecViolation,
            page: None,
            message: "x".into(),
            spec_section: None,
        });
        assert_eq!(sink.len(), 1);
        sink.clear();
        assert!(sink.is_empty());
    }

    #[test]
    fn warning_serializes_to_json() {
        let w = Warning {
            category: WarningCategory::SpecViolation,
            page: Some(0),
            message: "No newline after stream keyword".into(),
            spec_section: Some("7.3.8.1"),
        };
        let json = serde_json::to_string(&w).unwrap();
        assert!(json.contains("\"category\":\"spec_violation\""));
        assert!(json.contains("\"page\":0"));
        assert!(json.contains("\"spec_section\":\"7.3.8.1\""));
    }

    #[test]
    fn sink_thread_safe() {
        use std::sync::Arc;
        use std::thread;

        let sink = Arc::new(WarningSink::new());
        let mut handles = Vec::new();
        for i in 0..10 {
            let s = sink.clone();
            handles.push(thread::spawn(move || {
                s.push(Warning {
                    category: WarningCategory::Font,
                    page: Some(i),
                    message: format!("font warning {}", i),
                    spec_section: None,
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(sink.len(), 10);
    }
}
