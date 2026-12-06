//! Stream decoder implementations for PDF filters.
//!
//! This module provides decoders for various PDF compression and encoding filters:
//! - FlateDecode (zlib/deflate) - most common
//! - ASCIIHexDecode - hexadecimal encoding
//! - ASCII85Decode - base85 encoding
//! - LZWDecode - LZW compression
//! - RunLengthDecode - run-length encoding
//! - DCTDecode - JPEG (pass-through)
//! - CCITTFaxDecode - CCITT Fax compression (pass-through)
//! - JBIG2Decode - JBIG2 compression (pass-through)
//!
//! Decoders can be chained together in a filter pipeline.

use crate::error::{Error, Result};
use crate::parser_config::ParserOptions;

mod ascii85;
mod ascii_hex;
mod brotli;
pub(crate) mod ccitt;
mod ccitt_tables;
mod dct;
mod flate;
mod jbig2;
pub(crate) mod jpx;
mod lzw;
mod predictor;
mod runlength;

pub use ascii_hex::AsciiHexDecoder;
pub use ascii85::Ascii85Decoder;
pub use brotli::BrotliDecoder;
pub use ccitt::{CcittFaxDecoder, decode_complete_group4};
pub use dct::DctDecoder;
pub use flate::FlateDecoder;
pub use jbig2::Jbig2Decoder;
pub use lzw::LzwDecoder;
pub use predictor::{CcittParams, DecodeParams, PngPredictor, decode_predictor};
pub use runlength::RunLengthDecoder;

/// Security limits for decompression (decompression bomb protection).
///
/// PDF Spec: ISO 32000-1:2008 does not specify decompression limits, but these
/// are necessary security measures to prevent memory exhaustion attacks.
///
/// Default values:
/// - Max decompression ratio: 100:1 (compressed:decompressed)
/// - Max decompressed size: [`flate::DEFAULT_MAX_DECOMPRESSED_BYTES`] (256 MB),
///   overridable by the same environment variable
const DEFAULT_MAX_DECOMPRESSION_RATIO: u32 = 100;

/// Absolute output cap applied when a caller passes no [`ParserOptions`].
///
/// This is deliberately the SAME number `FlateDecoder` already enforces on its own
/// output rather than a second, lower one. A separate 100 MB cap here rejected
/// streams the flate stage had just produced and accepted, which discarded a real
/// page's entire text layer with nothing but a warning (GH#1754): one page of a
/// statistics textbook is a 24 MB compressed content stream that decodes to 194 MB
/// at a ratio of 8:1 — nothing like a bomb, and well inside the flate stage's 256 MB
/// ceiling. Deriving it from `flate::effective_limit()` also makes
/// `XBERG_NATIVE_PDF_MAX_DECOMPRESS_MB` mean what it says: one knob for the crate's
/// decompression ceiling, not one that governs the flate stage while a hardcoded
/// second limit silently overrides it downward.
///
/// Bomb protection is unchanged in kind, but be exact about which guard covers what.
/// The 100:1 ratio check below is what separates a bomb from a merely large stream
/// for flate. It cannot fire on a pure RunLength stream at all: the densest encoding
/// that filter permits is a `[129, byte]` pair — 2 input bytes for 128 output bytes —
/// so 64:1 is the most it can achieve and it never reaches the threshold. This
/// absolute cap is therefore RunLength's only guard. `StreamDecoder::decode` carries
/// the resolved cap (GH#1764) so `RunLengthDecoder` and `LzwDecoder` — the two filters
/// that can expand output far beyond their input — abort mid-decode once output
/// crosses it, instead of building the full expansion and only then having it
/// rejected here. ~keep
pub(crate) fn default_max_decompressed_size() -> usize {
    usize::try_from(flate::effective_limit()).unwrap_or(usize::MAX)
}

/// Shared mid-decode bound check for decoders that can expand output far beyond their
/// input (`RunLengthDecoder`, `LzwDecoder`). Returns an error naming both the observed
/// size and the limit as soon as `output_len` crosses `max_output_bytes`; `0` disables
/// the check. Called after every decoded unit rather than once at the end, so the
/// decoder can never build more than one unit past the cap (GH#1764). ~keep
pub(crate) fn check_output_cap(filter_name: &str, output_len: usize, max_output_bytes: usize) -> Result<()> {
    if max_output_bytes > 0 && output_len > max_output_bytes {
        return Err(Error::DecompressionLimit(format!(
            "{filter_name}: output size {output_len} bytes exceeds the {max_output_bytes} byte \
             safety limit; stream may be a decompression bomb"
        )));
    }
    Ok(())
}

/// Spend `len` produced bytes of the open work allowance ([`xberg_document_budget`]).
pub(crate) fn charge_decoded(len: usize) -> Result<()> {
    Ok(xberg_document_budget::spend_work(len as u64)?)
}

/// Hold one owned stage output in the open holding allowance for as long as the pipeline keeps it.
/// An output whose length fits but whose spare capacity does not gives the spare back first.
fn hold_stage(stage: &mut std::borrow::Cow<'_, [u8]>) -> Result<xberg_document_budget::Held> {
    let std::borrow::Cow::Owned(bytes) = stage else {
        return Ok(xberg_document_budget::Held::none());
    };
    if !xberg_document_budget::fits(bytes.capacity() as u64) && xberg_document_budget::fits(bytes.len() as u64) {
        bytes.shrink_to_fit();
    }
    Ok(xberg_document_budget::Held::new(bytes.capacity() as u64)?)
}

/// PDF stream filter types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// FlateDecode (deflate/zlib compression)
    FlateDecode,
    /// ASCIIHexDecode (hexadecimal encoding)
    ASCIIHexDecode,
    /// ASCII85Decode (base-85 encoding)
    ASCII85Decode,
    /// LZWDecode (Lempel-Ziv-Welch compression)
    LZWDecode,
    /// RunLengthDecode (run-length encoding)
    RunLengthDecode,
    /// DCTDecode (JPEG compression)
    DCTDecode,
    /// CCITTFaxDecode (CCITT Fax compression)
    CCITTFaxDecode,
    /// JBIG2Decode (JBIG2 compression)
    JBIG2Decode,
    /// JPXDecode (JPEG 2000 compression)
    JPXDecode,
    /// BrotliDecode (Brotli compression, PDF 2.0)
    BrotliDecode,
}

/// Trait for PDF stream decoders.
///
/// Each decoder implements a specific PDF filter algorithm and can decode
/// compressed or encoded stream data.
pub trait StreamDecoder {
    /// Decode the input data, aborting once decoded output would exceed `max_output_bytes`.
    ///
    /// # Arguments
    ///
    /// * `input` - The encoded/compressed data
    /// * `max_output_bytes` - Upper bound on decoded output size, in bytes. `0` disables
    ///   the check, matching [`crate::parser_config::ParserOptions::max_decompressed_size`]'s
    ///   convention. Decoders whose output cannot exceed their input (pass-through filters,
    ///   the ASCII encodings) may ignore this parameter. `FlateDecoder` enforces its own,
    ///   independently configured cap instead. `RunLengthDecoder` and `LzwDecoder` must honor
    ///   it: both can expand output far beyond their input, and previously built their entire
    ///   output before any caller checked it against a limit (GH#1764).
    ///
    /// # Returns
    ///
    /// The decoded data, or an error if decoding fails or `max_output_bytes` is exceeded
    /// before decoding completes.
    fn decode(&self, input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>>;

    /// Get the name of this decoder (e.g., "FlateDecode").
    fn name(&self) -> &str;
}

/// Normalize a PDF filter name, handling spec abbreviations and case variations.
///
/// PDF Spec: ISO 32000-1:2008, Table 6 — Standard filter abbreviations.
fn normalize_filter_name(name: &str) -> Result<&'static str> {
    match name {
        "FlateDecode" => return Ok("FlateDecode"),
        "ASCIIHexDecode" => return Ok("ASCIIHexDecode"),
        "ASCII85Decode" => return Ok("ASCII85Decode"),
        "LZWDecode" => return Ok("LZWDecode"),
        "RunLengthDecode" => return Ok("RunLengthDecode"),
        "DCTDecode" => return Ok("DCTDecode"),
        "CCITTFaxDecode" => return Ok("CCITTFaxDecode"),
        "JBIG2Decode" => return Ok("JBIG2Decode"),
        "JPXDecode" => return Ok("JPXDecode"),
        "BrotliDecode" => return Ok("BrotliDecode"),
        _ => {}
    }

    // PDF spec abbreviations (Table 6) ~keep
    match name {
        "Fl" => return Ok("FlateDecode"),
        "AHx" => return Ok("ASCIIHexDecode"),
        "A85" => return Ok("ASCII85Decode"),
        "LZW" => return Ok("LZWDecode"),
        "RL" => return Ok("RunLengthDecode"),
        "DCT" => return Ok("DCTDecode"),
        "CCF" => return Ok("CCITTFaxDecode"),
        _ => {}
    }

    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "flatedecode" => Ok("FlateDecode"),
        "asciihexdecode" => Ok("ASCIIHexDecode"),
        "ascii85decode" => Ok("ASCII85Decode"),
        "lzwdecode" => Ok("LZWDecode"),
        "runlengthdecode" => Ok("RunLengthDecode"),
        "dctdecode" => Ok("DCTDecode"),
        "ccittfaxdecode" => Ok("CCITTFaxDecode"),
        "jbig2decode" => Ok("JBIG2Decode"),
        "jpxdecode" => Ok("JPXDecode"),
        "brotlidecode" => Ok("BrotliDecode"),
        _ => Err(Error::UnsupportedFilter(name.to_string())),
    }
}

fn create_decoder(filter_name: &str) -> Result<Box<dyn StreamDecoder>> {
    let canonical = normalize_filter_name(filter_name)?;
    Ok(match canonical {
        "FlateDecode" => Box::new(FlateDecoder::default()),
        "ASCIIHexDecode" => Box::new(AsciiHexDecoder),
        "ASCII85Decode" => Box::new(Ascii85Decoder),
        "LZWDecode" => Box::new(LzwDecoder),
        "RunLengthDecode" => Box::new(RunLengthDecoder),
        "DCTDecode" => Box::new(DctDecoder),
        "CCITTFaxDecode" => Box::new(CcittFaxDecoder),
        "JBIG2Decode" => Box::new(Jbig2Decoder),
        "JPXDecode" => Box::new(jpx::JpxDecoder),
        "BrotliDecode" => Box::new(BrotliDecoder),
        // normalize_filter_name already returns Err for unknown filters ~keep
        _ => unreachable!(),
    })
}

/// Decode stream data using a filter pipeline.
///
/// PDF streams can have multiple filters applied in sequence. This function
/// applies each filter in order to decode the data.
///
/// # Arguments
///
/// * `data` - The raw stream data
/// * `filters` - List of filter names to apply in order
///
/// # Returns
///
/// The fully decoded data or an error if any filter fails.
///
/// # Examples
///
/// ```rust,no_run
/// use xberg_native_pdf::decoders::decode_stream;
///
/// let compressed_data = vec![/* compressed bytes */];
/// let filters = vec!["FlateDecode".to_string()];
/// let decoded = decode_stream(&compressed_data, &filters).unwrap();
/// ```
pub fn decode_stream(data: &[u8], filters: &[String]) -> Result<Vec<u8>> {
    decode_stream_with_params(data, filters, None)
}

/// Decode stream data with parser options (includes decompression bomb protection).
///
/// This function extends `decode_stream` by supporting parser options for
/// security limits and strict mode behavior.
///
/// # Arguments
///
/// * `data` - The raw stream data
/// * `filters` - List of filter names to apply in order
/// * `params` - Optional decode parameters (for predictors, etc.)
/// * `options` - Parser options for security limits
///
/// # Returns
///
/// The fully decoded data or an error if any filter fails or security limits are exceeded.
///
/// # Security
///
/// This function includes decompression bomb protection:
/// - Checks decompression ratio after each filter
/// - Checks the absolute output size limit after decompression, unconditionally
/// - Uses limits from `options` or defaults if None
pub fn decode_stream_with_options(
    data: &[u8],
    filters: &[String],
    params: Option<&DecodeParams>,
    options: Option<&ParserOptions>,
) -> Result<Vec<u8>> {
    decode_stream_with_options_and_expected_size(data, filters, PredictorPlacement::AfterFilters(params), options, None)
}

enum PredictorPlacement<'a> {
    AfterFilters(Option<&'a DecodeParams>),
    PerFilter(&'a [Option<DecodeParams>]),
}

pub(crate) fn supports_filter_predictor(filter: &str) -> bool {
    matches!(normalize_filter_name(filter), Ok("FlateDecode" | "LZWDecode"))
}

fn decode_stream_with_options_and_expected_size(
    data: &[u8],
    filters: &[String],
    predictors: PredictorPlacement<'_>,
    options: Option<&ParserOptions>,
    expected_filter_output_size: Option<usize>,
) -> Result<Vec<u8>> {
    let max_ratio = options
        .map(|o| o.max_decompression_ratio)
        .unwrap_or(DEFAULT_MAX_DECOMPRESSION_RATIO);
    let max_size = options
        .map(|o| o.max_decompressed_size)
        .unwrap_or_else(default_max_decompressed_size);

    let compressed_size = data.len();
    // The first stage reads the caller's bytes in place; only stage outputs are owned.
    let mut current = std::borrow::Cow::Borrowed(data);
    // The charge of the stage output `current` owns; replaced only after the next one is charged.
    let mut current_held = xberg_document_budget::Held::none();

    for (filter_index, filter_name) in filters.iter().enumerate() {
        let is_final_filter = filter_index + 1 == filters.len();
        let mut decoder = create_decoder(filter_name)?;
        // Open work and holding allowances narrow the output window to the smaller of what they
        // still permit, so no stage produces more than one byte (one unit for RunLength/LZW) past it.
        let work = xberg_document_budget::work_left()?;
        let holding = xberg_document_budget::holding_left()?;
        let (window, bound_by) = match (work, holding) {
            (Some(work), Some(holding)) if holding < work => (Some(holding), xberg_document_budget::Overrun::Holding),
            (None, Some(holding)) => (Some(holding), xberg_document_budget::Overrun::Holding),
            (work, _) => (work, xberg_document_budget::Overrun::Work),
        };
        let mut cap = max_size;
        let mut narrowed = false;
        if let Some(left) = window {
            if decoder.name() == "FlateDecode" {
                if left < flate::effective_limit().saturating_sub(1) {
                    // Flate rejects at `len >= limit`; `left + 1` lets exactly `left` bytes through.
                    decoder = Box::new(FlateDecoder::with_limit(left + 1));
                    narrowed = true;
                }
            } else if max_size == 0 || left < max_size as u64 {
                // `0` would disable the cap; a spent allowance still stops after one unit.
                cap = usize::try_from(left).unwrap_or(usize::MAX).max(1);
                narrowed = true;
            }
        }

        let produced = match decoder.decode(&current, cap) {
            Err(Error::DecompressionLimit(_)) if narrowed => {
                let reached = window.unwrap_or_default().saturating_add(1);
                // The whole stream is at least this long: if that already breaks the ratio, the
                // ratio rejection an unbounded decode reaches is kept.
                let ratio_exceeded = max_ratio > 0
                    && compressed_size > 0
                    && !(is_final_filter && expected_filter_output_size.is_some())
                    && reached / compressed_size as u64 > max_ratio as u64;
                let first = xberg_document_budget::overrun(bound_by);
                return Err(if ratio_exceeded {
                    Error::DecompressionLimit(format!(
                        "Decompression bomb detected: ratio over {max_ratio}:1 (compressed: {compressed_size} bytes, \
                         decompressed: more than {reached} bytes)"
                    ))
                } else {
                    first.into()
                });
            }
            result => result?,
        };
        current = std::borrow::Cow::Owned(produced);

        // SECURITY: Check decompression ratio after each filter. Image callers may
        // provide the exact byte count implied by Width x Height x components x bpc
        // (including predictor framing). A matching raster expansion is bounded by
        // document dimensions and the absolute cap below, so ratio alone is not a
        // useful bomb signal for it. Arbitrary streams receive no exception.
        // PDF Spec: ISO 32000-1:2008 does not specify limits, but this is a
        // critical security measure to prevent decompression bomb attacks. ~keep
        let matches_expected_size = is_final_filter && expected_filter_output_size == Some(current.len());
        if max_ratio > 0 && compressed_size > 0 && !matches_expected_size {
            let ratio = current.len() as u64 / compressed_size.max(1) as u64;
            if ratio > max_ratio as u64 {
                return Err(Error::DecompressionLimit(format!(
                    "Decompression bomb detected: ratio {}:1 exceeds limit {}:1 (compressed: {} bytes, decompressed: {} bytes)",
                    ratio,
                    max_ratio,
                    compressed_size,
                    current.len()
                )));
            }
        }

        // SECURITY: Check maximum decompressed size ~keep
        if max_size > 0 && current.len() > max_size {
            return Err(Error::DecompressionLimit(format!(
                "Decompression bomb detected: decompressed size {} bytes exceeds limit {} bytes",
                current.len(),
                max_size
            )));
        }
        // Charged after the stage's own checks, so a stream they reject keeps its reason.
        charge_decoded(current.len())?;
        current_held = hold_stage(&mut current)?;
        if let PredictorPlacement::PerFilter(stages) = predictors
            && let Some(Some(params)) = stages.get(filter_index)
            && params.predictor != 1
        {
            current = std::borrow::Cow::Owned(decode_predictor(&current, params)?);
            charge_decoded(current.len())?;
            current_held = hold_stage(&mut current)?;
        }
    }

    if let PredictorPlacement::AfterFilters(Some(params)) = predictors
        && params.predictor != 1
    {
        current = std::borrow::Cow::Owned(decode_predictor(&current, params)?);
        charge_decoded(current.len())?;
        current_held = hold_stage(&mut current)?;
    }

    // The output leaves counted only where a caller holds it again (page and Form caches).
    drop(current_held);
    Ok(current.into_owned())
}

/// Decode stream data using a filter pipeline with optional decode parameters.
///
/// This function extends `decode_stream` by supporting decode parameters
/// (e.g., PNG predictors) that are applied after the main filters.
///
/// This is the entry point used by every production call site (object and
/// xref-stream decoding), neither of which has a `ParserOptions` to thread
/// through. It delegates to [`decode_stream_with_options`] with `options:
/// None` so those callers still get the default decompression-bomb guard
/// (100:1 ratio, 256 MB output cap by default — overridable via
/// `XBERG_NATIVE_PDF_MAX_DECOMPRESS_MB`) rather than none at all — without that,
/// chained filters like `RunLengthDecode` or `LZWDecode` have no cap of their
/// own and a few KB of input can expand by orders of magnitude before this
/// function ever returns.
///
/// # Arguments
///
/// * `data` - The raw stream data
/// * `filters` - List of filter names to apply in order
/// * `params` - Optional decode parameters (for predictors, etc.)
///
/// # Returns
///
/// The fully decoded data or an error if any filter fails or the default
/// decompression-bomb limits are exceeded.
pub fn decode_stream_with_params(data: &[u8], filters: &[String], params: Option<&DecodeParams>) -> Result<Vec<u8>> {
    decode_stream_with_options(data, filters, params, None)
}

/// Decode an image stream while allowing a high-ratio expansion only when it
/// exactly matches the byte count implied by the image dictionary.
pub(crate) fn decode_stream_with_params_and_expected_size(
    data: &[u8],
    filters: &[String],
    params: Option<&DecodeParams>,
    expected_filter_output_size: usize,
) -> Result<Vec<u8>> {
    decode_stream_with_options_and_expected_size(
        data,
        filters,
        PredictorPlacement::AfterFilters(params),
        None,
        Some(expected_filter_output_size),
    )
}

pub(crate) fn decode_stream_with_filter_predictors(
    data: &[u8],
    filters: &[String],
    predictors: &[Option<DecodeParams>],
    expected_filter_output_size: Option<usize>,
) -> Result<Vec<u8>> {
    decode_stream_with_options_and_expected_size(
        data,
        filters,
        PredictorPlacement::PerFilter(predictors),
        None,
        expected_filter_output_size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    #[test]
    fn test_decode_stream_no_filters() {
        let data = b"Hello, World!";
        let result = decode_stream(data, &[]).unwrap();
        assert_eq!(result, data);
    }

    #[test]
    fn test_decode_stream_unsupported_filter() {
        let data = b"test";
        let filters = vec!["UnsupportedFilter".to_string()];
        let result = decode_stream(data, &filters);
        assert!(result.is_err());
        match result {
            Err(crate::error::Error::UnsupportedFilter(name)) => {
                assert_eq!(name, "UnsupportedFilter");
            }
            _ => panic!("Expected UnsupportedFilter error"),
        }
    }

    #[test]
    fn test_decode_stream_pipeline() {
        let data = b"48656C6C6F";
        let filters = vec!["ASCIIHexDecode".to_string()];
        let result = decode_stream(data, &filters).unwrap();
        assert_eq!(result, b"Hello");
    }

    #[test]
    fn test_normalize_filter_abbreviations() {
        assert_eq!(normalize_filter_name("A85").unwrap(), "ASCII85Decode");
        assert_eq!(normalize_filter_name("AHx").unwrap(), "ASCIIHexDecode");
        assert_eq!(normalize_filter_name("LZW").unwrap(), "LZWDecode");
        assert_eq!(normalize_filter_name("Fl").unwrap(), "FlateDecode");
        assert_eq!(normalize_filter_name("RL").unwrap(), "RunLengthDecode");
        assert_eq!(normalize_filter_name("CCF").unwrap(), "CCITTFaxDecode");
        assert_eq!(normalize_filter_name("DCT").unwrap(), "DCTDecode");
    }

    #[test]
    fn test_normalize_filter_case_insensitive() {
        assert_eq!(normalize_filter_name("Flatedecode").unwrap(), "FlateDecode");
        assert_eq!(normalize_filter_name("FLATEDECODE").unwrap(), "FlateDecode");
        assert_eq!(normalize_filter_name("flatedecode").unwrap(), "FlateDecode");
        assert_eq!(normalize_filter_name("ascii85decode").unwrap(), "ASCII85Decode");
        assert_eq!(normalize_filter_name("ASCIIHEXDECODE").unwrap(), "ASCIIHexDecode");
    }

    #[test]
    fn test_normalize_filter_unknown() {
        let result = normalize_filter_name("BogusFilter");
        assert!(result.is_err());
        match result {
            Err(crate::error::Error::UnsupportedFilter(name)) => {
                assert_eq!(name, "BogusFilter");
            }
            _ => panic!("Expected UnsupportedFilter error"),
        }
    }

    #[test]
    fn test_decode_stream_with_abbreviation() {
        let data = b"48656C6C6F";
        let filters = vec!["AHx".to_string()];
        let result = decode_stream(data, &filters).unwrap();
        assert_eq!(result, b"Hello");
    }

    /// GH: this crate's `crates/xberg/tests/fixtures/ocr/scanned_hello.pdf` is a plain,
    /// mostly-white scanned page whose ASCII85+Flate image stream decodes to exactly
    /// 4,200,000 bytes — a 1000x1400 RGB raster — at a cumulative ratio of 170:1 and a
    /// Flate-stage ratio of 182:1, both well past the 100:1 `DEFAULT_MAX_DECOMPRESSION_RATIO`.
    /// Before gating the ratio check on `MIN_SIZE_FOR_RATIO_CHECK`, this
    /// stream was rejected outright as a "decompression bomb", silently
    /// blanking the rendered page (`render_image` returns `Err`, the page
    /// renders all-white, OCR correctly finds no text on a blank page). A
    /// solid-colour 4.2 MB payload compresses to a tiny fraction of its size
    /// too, so this reproduces the same "small absolute output, high ratio"
    /// shape without needing the real fixture bytes.
    #[test]
    fn small_high_ratio_image_stream_decodes_despite_ratio_over_limit() {
        const DECOMPRESSED_LEN: usize = 4_200_000; // 1000 * 1400 * 3, matching the RGB fixture

        let original = vec![0xFFu8; DECOMPRESSED_LEN];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        // Sanity-check the test setup: a solid-colour payload must compress well past the
        // 100:1 default ratio limit, otherwise this test would not exercise the guard at all.
        let ratio = DECOMPRESSED_LEN as u64 / compressed.len().max(1) as u64;
        assert!(
            ratio > DEFAULT_MAX_DECOMPRESSION_RATIO as u64,
            "test setup must produce a ratio over the default limit to be meaningful, got {ratio}:1"
        );

        let filters = vec!["FlateDecode".to_string()];
        let result = decode_stream_with_params_and_expected_size(&compressed, &filters, None, DECOMPRESSED_LEN)
            .expect("a 4.2 MB image stream must decode despite exceeding the ratio limit");
        assert_eq!(
            result.len(),
            DECOMPRESSED_LEN,
            "decoded output must be the full 4,200,000-byte raster, not truncated or rejected"
        );
    }

    #[test]
    fn high_ratio_stream_with_mismatched_image_size_is_rejected() {
        const DECOMPRESSED_LEN: usize = 4_200_000;

        let original = vec![0xFFu8; DECOMPRESSED_LEN];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();
        let filters = vec!["FlateDecode".to_string()];

        let error = decode_stream_with_params_and_expected_size(&compressed, &filters, None, DECOMPRESSED_LEN + 1)
            .expect_err("a high-ratio stream that does not match the raster dimensions must be rejected");
        assert!(error.to_string().contains("Decompression bomb detected: ratio"));
    }

    /// A 2480 x 3506 RGB raster is an A4 page at roughly 300 dpi. Mostly-white
    /// scans of this size legitimately exceed the default 100:1 ratio, but the
    /// decoded allocation is bounded and must not be mistaken for a bomb.
    #[test]
    fn a4_rgb_scan_decodes_despite_ratio_over_limit() {
        const WIDTH: usize = 2480;
        const HEIGHT: usize = 3506;
        const RGB_COMPONENTS: usize = 3;
        const DECOMPRESSED_LEN: usize = WIDTH * HEIGHT * RGB_COMPONENTS;
        let original = vec![0xFFu8; DECOMPRESSED_LEN];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();
        let ratio = DECOMPRESSED_LEN as u64 / compressed.len().max(1) as u64;
        assert!(ratio > DEFAULT_MAX_DECOMPRESSION_RATIO as u64);

        let filters = vec!["FlateDecode".to_string()];
        let result = decode_stream_with_params_and_expected_size(&compressed, &filters, None, DECOMPRESSED_LEN)
            .expect("a bounded 300-dpi RGB scan must not be rejected as a decompression bomb");
        assert_eq!(result.len(), DECOMPRESSED_LEN);
    }

    /// A genuine decompression bomb — high ratio AND an absolute output large enough to
    /// matter — must still be rejected. This is the guardrail test: a fix that merely
    /// raised or removed the ratio limit would pass the test above while leaving actual
    /// bombs unguarded. The output here (64 MB) sits below the absolute cap
    /// [`default_max_decompressed_size`] resolves to, so rejection can only come from the
    /// ratio check — proving the ratio guard itself still fires once output clears the
    /// floor, rather than having been disabled altogether.
    #[test]
    fn generic_bomb_below_absolute_cap_is_rejected_by_ratio_check() {
        const DECOMPRESSED_LEN: usize = 64 * 1024 * 1024;
        assert!(DECOMPRESSED_LEN < default_max_decompressed_size());

        let original = vec![0u8; DECOMPRESSED_LEN];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let filters = vec!["FlateDecode".to_string()];
        let result = decode_stream_with_options(&compressed, &filters, None, None);

        match result {
            Err(Error::DecompressionLimit(message)) => {
                assert!(
                    message.contains("Decompression bomb detected: ratio"),
                    "a bomb above the floor and below the absolute cap must be caught by the \
                     ratio check specifically, got: {message}"
                );
            }
            other => panic!("expected a ratio-based Decode error, got: {other:?}"),
        }
    }

    /// GH#1754. The pipeline's implicit absolute cap (the one used when a caller passes
    /// no `ParserOptions`, which every page-content decode does) was a hardcoded 100 MB
    /// while `FlateDecoder`'s own ceiling is 256 MB. A stream the flate stage had just
    /// produced and accepted was therefore rejected one line later, and the caller —
    /// per-page text extraction — turned that `Err` into an empty page with nothing but
    /// a warning. The carrier was page 574 of a statistics textbook: a 24 MB content
    /// stream decoding to 194 MB at a ratio of 8:1, which is nothing like a bomb.
    ///
    /// This reproduces the shape at the smallest size that crosses the old boundary:
    /// output just past 100 MB at a ratio far under the 100:1 bomb threshold.
    /// `Compression::none()` gives that ratio for free — stored deflate blocks, so
    /// both the encode and the decode run at memcpy speed — and the payload is fed in
    /// chunks so no third copy of it is ever materialised.
    #[test]
    fn should_accept_a_large_low_ratio_stream_the_flate_stage_itself_allows() {
        const OLD_PIPELINE_CAP: usize = 100 * 1024 * 1024;
        const CHUNK: usize = 1024 * 1024;
        const CHUNKS: usize = OLD_PIPELINE_CAP / CHUNK + 1;
        const DECOMPRESSED_LEN: usize = CHUNK * CHUNKS;

        const {
            assert!(
                DECOMPRESSED_LEN > OLD_PIPELINE_CAP,
                "the fixture must cross the cap it exists to test"
            )
        };
        assert!(
            DECOMPRESSED_LEN < default_max_decompressed_size(),
            "the default cap must be the flate stage's own ceiling, not a second lower one"
        );

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::none());
        let chunk = vec![0u8; CHUNK];
        for _ in 0..CHUNKS {
            encoder.write_all(&chunk).unwrap();
        }
        drop(chunk);
        let compressed = encoder.finish().unwrap();

        let ratio = DECOMPRESSED_LEN as u64 / compressed.len().max(1) as u64;
        assert!(
            ratio <= DEFAULT_MAX_DECOMPRESSION_RATIO as u64,
            "the fixture must be rejectable only by the absolute cap, not the ratio check; ratio was {ratio}:1"
        );

        let filters = vec!["FlateDecode".to_string()];
        let decoded = decode_stream_with_options(&compressed, &filters, None, None)
            .expect("a large, low-ratio stream inside the flate ceiling must not be read as a bomb");
        assert_eq!(decoded.len(), DECOMPRESSED_LEN);
    }

    use xberg_document_budget::with_budget;

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// The allowance admits exactly its size, rejects the next byte with a typed work limit, and
    /// stays spent for every later decode of the same allowance.
    #[test]
    fn decode_work_admits_its_size_and_rejects_the_next_byte() {
        let plain: Vec<u8> = (0..1000u32).map(|i| (i % 7) as u8).collect();
        let flate = zlib(&plain);
        let filters = vec!["FlateDecode".to_string()];
        let unbounded = decode_stream(&flate, &filters).unwrap();

        let (exact, exhausted) = with_budget(Some(1000), None, || decode_stream(&flate, &filters));
        assert_eq!(exact.unwrap(), unbounded);
        assert!(exhausted.is_none());

        let (over, exhausted) = with_budget(Some(999), None, || {
            let first = decode_stream(&flate, &filters);
            let later = decode_stream(b"41", &["ASCIIHexDecode".to_string()]);
            (first, later)
        });
        assert!(matches!(over.0, Err(Error::DecodeWorkLimit(_))), "{:?}", over.0);
        assert!(matches!(over.1, Err(Error::DecodeWorkLimit(_))), "{:?}", over.1);
        assert!(exhausted.is_some());
        // Outside the allowance nothing is charged or limited.
        assert_eq!(decode_stream(&flate, &filters).unwrap(), unbounded);
    }

    /// Every produced stage is work, intermediate ones included; a non-Flate stage meets the same
    /// window as Flate does.
    #[test]
    fn decode_work_counts_every_stage() {
        let plain = vec![b'x'; 300];
        let hex: Vec<u8> = zlib(&plain).iter().flat_map(|b| format!("{b:02X}").into_bytes()).collect();
        let filters = vec!["ASCIIHexDecode".to_string(), "FlateDecode".to_string()];
        let compressed_len = zlib(&plain).len() as u64;

        let (ok, exhausted) = with_budget(Some(compressed_len + 300), None, || decode_stream(&hex, &filters));
        assert_eq!(ok.unwrap(), plain);
        assert!(exhausted.is_none());
        let (short, exhausted) = with_budget(Some(compressed_len + 299), None, || decode_stream(&hex, &filters));
        assert!(matches!(short, Err(Error::DecodeWorkLimit(_))), "{short:?}");
        assert!(exhausted.is_some());
        let (first_stage, _) = with_budget(Some(compressed_len - 1), None, || decode_stream(&hex, &filters));
        assert!(matches!(first_stage, Err(Error::DecodeWorkLimit(_))), "{first_stage:?}");
    }

    /// A stream whose ratio is already a bomb at the narrowed window keeps the ratio rejection it
    /// has without an allowance.
    #[test]
    fn decode_work_keeps_the_ratio_rejection() {
        let flate = zlib(&vec![0u8; 1 << 20]);
        let filters = vec!["FlateDecode".to_string()];
        assert!(matches!(decode_stream(&flate, &filters), Err(Error::DecompressionLimit(_))));
        let (narrowed, exhausted) = with_budget(Some(1 << 19), None, || decode_stream(&flate, &filters));
        assert!(matches!(narrowed, Err(Error::DecompressionLimit(_))), "{narrowed:?}");
        assert!(exhausted.is_some());
    }

    /// Two stage outputs that exist at once are held together; the smallest allowance that admits
    /// the decode is at least their sum, the next byte less is a holding limit, and every charge
    /// is returned once the pipeline hands its output back.
    #[test]
    fn decode_holding_counts_coexisting_stages_and_returns_them() {
        let plain = vec![b'x'; 300];
        let flate = zlib(&plain);
        let hex: Vec<u8> = flate.iter().flat_map(|b| format!("{b:02X}").into_bytes()).collect();
        let filters = vec!["ASCIIHexDecode".to_string(), "FlateDecode".to_string()];
        let unbounded = decode_stream(&hex, &filters).unwrap();
        let run = |holding: u64| {
            with_budget(None, Some(holding), || {
                let decoded = decode_stream(&hex, &filters);
                (decoded, xberg_document_budget::holding_left())
            })
        };
        // The smallest admitting allowance, found over a bounded range (the result is monotone).
        let (mut low, mut high) = (0u64, 1u64 << 20);
        while low < high {
            let mid = (low + high) / 2;
            if run(mid).0.0.is_ok() { high = mid } else { low = mid + 1 }
        }
        assert!(low >= (flate.len() + plain.len()) as u64, "both stages are held at once: {low}");
        let ((decoded, left), overrun) = run(low);
        assert_eq!(decoded.unwrap(), unbounded);
        assert_eq!(left, Ok(Some(low)), "every stage charge is returned");
        assert_eq!(overrun, None);
        let ((decoded, _), overrun) = run(low - 1);
        assert!(matches!(decoded, Err(Error::HoldingLimit(_))), "{decoded:?}");
        assert_eq!(overrun, Some(xberg_document_budget::Overrun::Holding));
    }

    /// A stream that would break the ratio keeps its ratio rejection under a holding window too.
    #[test]
    fn decode_holding_window_keeps_the_ratio_rejection() {
        let flate = zlib(&vec![0u8; 1 << 20]);
        let filters = vec!["FlateDecode".to_string()];
        let (narrowed, exhausted) = with_budget(None, Some(1 << 19), || decode_stream(&flate, &filters));
        assert!(matches!(narrowed, Err(Error::DecompressionLimit(_))), "{narrowed:?}");
        assert!(exhausted.is_some());
    }
}
