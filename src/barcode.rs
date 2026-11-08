//! Barcodes drawn from a ticket's `ticketToken`, as SVG for the web UI.

use anyhow::{Result, anyhow};
use rxing::Writer;

use crate::model::{Barcode, BarcodeFormat};

fn rxing_format(format: BarcodeFormat) -> rxing::BarcodeFormat {
    match format {
        BarcodeFormat::Qr => rxing::BarcodeFormat::QR_CODE,
        BarcodeFormat::Aztec => rxing::BarcodeFormat::AZTEC,
        BarcodeFormat::Pdf417 => rxing::BarcodeFormat::PDF_417,
        BarcodeFormat::DataMatrix => rxing::BarcodeFormat::DATA_MATRIX,
        BarcodeFormat::Code128 => rxing::BarcodeFormat::CODE_128,
        BarcodeFormat::Code39 => rxing::BarcodeFormat::CODE_39,
    }
}

/// The quiet zone each symbology's spec asks for, in modules.
fn quiet_zone(format: BarcodeFormat) -> u32 {
    match format {
        BarcodeFormat::Qr => 4,
        BarcodeFormat::Aztec | BarcodeFormat::DataMatrix | BarcodeFormat::Pdf417 => 2,
        BarcodeFormat::Code128 | BarcodeFormat::Code39 => 10,
    }
}

fn is_linear(format: BarcodeFormat) -> bool {
    matches!(format, BarcodeFormat::Code128 | BarcodeFormat::Code39)
}

/// The barcode as an SVG, one unit per module, scaled by whatever
/// shows it. Dark modules are drawn black on white with the quiet
/// zone the symbology needs, which is what scanners expect whatever
/// the page's colour scheme.
pub fn svg(barcode: &Barcode) -> Result<String> {
    // Zero width asks for the symbol's own module count; a linear code
    // has no height of its own, so it is given one.
    let height = if is_linear(barcode.format) { 40 } else { 0 };
    // The margins rxing would add differ by format; add them here instead.
    let hints = rxing::EncodeHints::default().with(rxing::EncodeHintValue::Margin("0".to_string()));
    let matrix = rxing::MultiFormatWriter
        .encode_with_hints(
            &barcode.data,
            &rxing_format(barcode.format),
            0,
            height,
            &hints,
        )
        .map_err(|e| anyhow!("can't encode {} barcode: {e}", barcode.format.as_str()))?;
    let (width, height) = (matrix.width(), matrix.height());
    let quiet = quiet_zone(barcode.format);
    let mut path = String::new();
    for y in 0..height {
        let mut x = 0;
        while x < width {
            if !matrix.get(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < width && matrix.get(x, y) {
                x += 1;
            }
            path.push_str(&format!(
                "M{} {}h{}v1h-{}z",
                start + quiet,
                y + quiet,
                x - start,
                x - start
            ));
        }
    }
    let (w, h) = (width + 2 * quiet, height + 2 * quiet);
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w} {h}\" shape-rendering=\"crispEdges\">\
         <rect width=\"{w}\" height=\"{h}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qr_code_is_square_with_a_quiet_zone() {
        let svg = svg(&Barcode {
            format: BarcodeFormat::Qr,
            data: "ABC123".to_string(),
        })
        .unwrap();
        // Version 1: 21 modules plus four either side.
        // The finder pattern's top edge starts at the quiet zone.
        assert!(svg.starts_with(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 29 29\" \
             shape-rendering=\"crispEdges\"><rect width=\"29\" height=\"29\" fill=\"#fff\"/>\
             <path d=\"M4 4h7v1h-7z"
        ));
    }

    #[test]
    fn a_linear_code_is_given_height() {
        let svg = svg(&Barcode {
            format: BarcodeFormat::Code128,
            data: "TICKET123".to_string(),
        })
        .unwrap();
        assert!(svg.contains(" 60\""), "{svg}");
    }

    #[test]
    fn every_format_encodes() {
        for format in [
            BarcodeFormat::Qr,
            BarcodeFormat::Aztec,
            BarcodeFormat::Pdf417,
            BarcodeFormat::DataMatrix,
            BarcodeFormat::Code128,
            BarcodeFormat::Code39,
        ] {
            let data = "TICKET123".to_string();
            assert!(svg(&Barcode { format, data }).is_ok(), "{format:?}");
        }
    }
}
