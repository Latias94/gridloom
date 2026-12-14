//! Bounded streaming RFC-4180 CSV and plain/quoted TSV codecs.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{CapacityError, CapacityKind, GridError};
use crate::source::CellValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsvDialect {
    Plain,
    Quoted,
}

pub trait ClipboardSink {
    fn write_str(&mut self, s: &str) -> Result<(), CapacityError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedStringSink {
    max_bytes: usize,
    output: String,
}

impl BoundedStringSink {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            output: String::new(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.output
    }

    pub fn into_string(self) -> String {
        self.output
    }

    pub fn bytes_written(&self) -> usize {
        self.output.len()
    }
}

impl ClipboardSink for BoundedStringSink {
    fn write_str(&mut self, s: &str) -> Result<(), CapacityError> {
        let required = self.output.len().saturating_add(s.len());
        if required > self.max_bytes {
            return Err(CapacityError {
                kind: CapacityKind::ClipboardBytes,
                required,
                available: self.max_bytes,
            });
        }
        self.output.push_str(s);
        Ok(())
    }
}

pub fn encode_tsv_row(
    cells: &[CellValue<'_>],
    dialect: TsvDialect,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    encode_delimited_row(cells, b'\t', matches!(dialect, TsvDialect::Quoted), sink)
}

pub fn encode_csv_row(
    cells: &[CellValue<'_>],
    crlf: bool,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    encode_delimited_row(cells, b',', true, sink)?;
    sink.write_str(if crlf { "\r\n" } else { "\n" })
        .map_err(GridError::Capacity)
}

fn encode_delimited_row(
    cells: &[CellValue<'_>],
    delimiter: u8,
    quote_special: bool,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    let texts: Vec<String> = cells.iter().copied().map(cell_to_string).collect();
    if !quote_special
        && texts.iter().any(|text| {
            text.as_bytes()
                .iter()
                .any(|&byte| byte == delimiter || byte == b'\n' || byte == b'\r')
        })
    {
        return Err(GridError::InvalidInput);
    }

    for (index, text) in texts.iter().enumerate() {
        if index != 0 {
            sink.write_str(if delimiter == b'\t' { "\t" } else { "," })
                .map_err(GridError::Capacity)?;
        }
        let needs_quotes = quote_special
            && text
                .as_bytes()
                .iter()
                .any(|&byte| byte == delimiter || byte == b'\n' || byte == b'\r' || byte == b'"');
        if !needs_quotes {
            sink.write_str(text).map_err(GridError::Capacity)?;
            continue;
        }
        sink.write_str("\"").map_err(GridError::Capacity)?;
        let mut start = 0;
        for (offset, character) in text.char_indices() {
            if character == '"' {
                sink.write_str(&text[start..offset])
                    .map_err(GridError::Capacity)?;
                sink.write_str("\"\"").map_err(GridError::Capacity)?;
                start = offset + character.len_utf8();
            }
        }
        sink.write_str(&text[start..])
            .map_err(GridError::Capacity)?;
        sink.write_str("\"").map_err(GridError::Capacity)?;
    }
    Ok(())
}

fn cell_to_string(cell: CellValue<'_>) -> String {
    match cell {
        CellValue::Null => String::new(),
        CellValue::Bool(value) => alloc::format!("{value}"),
        CellValue::Int(value) => alloc::format!("{value}"),
        CellValue::Float(value) => alloc::format!("{value}"),
        CellValue::Text(value) => String::from(value),
        CellValue::Bytes(value) => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut text = String::with_capacity(value.len().saturating_mul(2));
            for &byte in value {
                text.push(HEX[(byte >> 4) as usize] as char);
                text.push(HEX[(byte & 0x0f) as usize] as char);
            }
            text
        }
        CellValue::Custom(value) => alloc::format!("{value}"),
    }
}

pub fn parse_tsv(
    input: &str,
    dialect: TsvDialect,
    max_cells: usize,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_delimited(
        input,
        b'\t',
        matches!(dialect, TsvDialect::Quoted),
        max_cells,
    )
}

pub fn parse_csv(input: &str, max_cells: usize) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_delimited(input, b',', true, max_cells)
}

fn parse_delimited(
    input: &str,
    delimiter: u8,
    allow_quotes: bool,
    max_cells: usize,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = input.as_bytes();
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut index = 0;
    let mut total_cells = 0;
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut field_started = false;
    let mut ended_with_newline = false;

    while index < bytes.len() {
        if in_quotes {
            if bytes[index] == b'"' {
                if bytes.get(index + 1) == Some(&b'"') {
                    field.push('"');
                    index += 2;
                } else {
                    in_quotes = false;
                    after_quote = true;
                    index += 1;
                }
            } else {
                let character = input[index..]
                    .chars()
                    .next()
                    .ok_or(GridError::InvalidInput)?;
                field.push(character);
                index += character.len_utf8();
            }
            ended_with_newline = false;
            continue;
        }

        if after_quote {
            if bytes[index] == delimiter {
                push_cell(&mut row, &mut field, &mut total_cells, max_cells)?;
                after_quote = false;
                field_started = false;
                index += 1;
                ended_with_newline = false;
                continue;
            }
            if let Some(length) = newline_len(bytes, index) {
                push_cell(&mut row, &mut field, &mut total_cells, max_cells)?;
                rows.push(core::mem::take(&mut row));
                after_quote = false;
                field_started = false;
                index += length;
                ended_with_newline = true;
                continue;
            }
            return Err(GridError::InvalidInput);
        }

        if bytes[index] == delimiter {
            push_cell(&mut row, &mut field, &mut total_cells, max_cells)?;
            field_started = false;
            index += 1;
            ended_with_newline = false;
            continue;
        }
        if let Some(length) = newline_len(bytes, index) {
            push_cell(&mut row, &mut field, &mut total_cells, max_cells)?;
            rows.push(core::mem::take(&mut row));
            field_started = false;
            index += length;
            ended_with_newline = true;
            continue;
        }
        if allow_quotes && bytes[index] == b'"' {
            if field_started || !field.is_empty() {
                return Err(GridError::InvalidInput);
            }
            in_quotes = true;
            field_started = true;
            index += 1;
            ended_with_newline = false;
            continue;
        }
        let character = input[index..]
            .chars()
            .next()
            .ok_or(GridError::InvalidInput)?;
        field.push(character);
        field_started = true;
        index += character.len_utf8();
        ended_with_newline = false;
    }

    if in_quotes {
        return Err(GridError::InvalidInput);
    }
    if !ended_with_newline || !row.is_empty() || !field.is_empty() || field_started {
        push_cell(&mut row, &mut field, &mut total_cells, max_cells)?;
        rows.push(row);
    }
    Ok(rows)
}

fn newline_len(bytes: &[u8], index: usize) -> Option<usize> {
    match bytes.get(index) {
        Some(b'\r') if bytes.get(index + 1) == Some(&b'\n') => Some(2),
        Some(b'\n' | b'\r') => Some(1),
        _ => None,
    }
}

fn push_cell(
    row: &mut Vec<Box<str>>,
    field: &mut String,
    total_cells: &mut usize,
    max_cells: usize,
) -> Result<(), GridError> {
    let required = total_cells.saturating_add(1);
    if required > max_cells {
        return Err(GridError::Capacity(CapacityError {
            kind: CapacityKind::ClipboardBytes,
            required,
            available: max_cells,
        }));
    }
    row.push(core::mem::take(field).into_boxed_str());
    *total_cells = required;
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::{format, string::String, vec};

    use super::*;

    #[test]
    fn quoted_tsv_round_trips_tabs_newlines_quotes_and_bom() {
        let cells = [
            CellValue::Text("plain"),
            CellValue::Text("a\tb\nc\r\"d"),
            CellValue::Text(""),
        ];
        let mut sink = BoundedStringSink::new(1024);
        encode_tsv_row(&cells, TsvDialect::Quoted, &mut sink).unwrap();
        let parsed = parse_tsv(
            &format!("\u{feff}{}\n", sink.as_str()),
            TsvDialect::Quoted,
            10,
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![vec![
                Box::from("plain"),
                Box::from("a\tb\nc\r\"d"),
                Box::from("")
            ]]
        );
    }

    #[test]
    fn csv_supports_crlf_multiline_quotes_and_trailing_empty_cells() {
        let cells = [
            CellValue::Text("a,b"),
            CellValue::Text("line1\nline2"),
            CellValue::Text("x\"y"),
            CellValue::Text(""),
        ];
        let mut sink = BoundedStringSink::new(1024);
        encode_csv_row(&cells, true, &mut sink).unwrap();
        assert_eq!(
            parse_csv(&format!("\u{feff}{}", sink.as_str()), 20).unwrap(),
            vec![vec![
                Box::from("a,b"),
                Box::from("line1\nline2"),
                Box::from("x\"y"),
                Box::from("")
            ]]
        );
        assert_eq!(
            parse_csv("a,b\n\n", 20).unwrap(),
            vec![vec![Box::from("a"), Box::from("b")], vec![Box::from("")]]
        );
    }

    #[test]
    fn plain_tsv_rejects_controls_and_sink_is_bounded() {
        let mut sink = BoundedStringSink::new(3);
        sink.write_str("abc").unwrap();
        let before = String::from(sink.as_str());
        assert!(matches!(sink.write_str("d"), Err(CapacityError { .. })));
        assert_eq!(sink.as_str(), before);
        let mut sink = BoundedStringSink::new(100);
        assert_eq!(
            encode_tsv_row(
                &[CellValue::Text("bad\tvalue")],
                TsvDialect::Plain,
                &mut sink
            ),
            Err(GridError::InvalidInput)
        );
        assert!(matches!(parse_csv("a,b,c", 2), Err(GridError::Capacity(_))));
    }
}
