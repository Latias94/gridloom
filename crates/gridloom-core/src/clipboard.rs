//! Bounded streaming RFC-4180 CSV and plain/quoted TSV codecs.
//!
//! Encodes directly to a [`ClipboardSink`] using small stack buffers (zero full-row
//! string pre-allocation) and supports row-level rollback on [`BoundedStringSink`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::column::{ColumnDef, ColumnFlags, SolvedColumns};
use crate::edit::{CellPatch, DuplicateTargetPolicy, dedup_batch_patches};
use crate::error::{CapacityError, CapacityKind, GridError, PlanError};
use crate::id::{DisplayKey, ViewRank, WriteTarget};
use crate::pipeline::PreparedView;
use crate::selection::CellRange;
use crate::source::{CellValue, DataSource, OwnedValue, Read};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsvDialect {
    Plain,
    Quoted,
}

/// Hard budgets protecting clipboard parsing from memory amplification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseLimits {
    pub max_cells: usize,
    pub max_input_bytes: usize,
    pub max_field_bytes: usize,
}

impl ParseLimits {
    pub const fn with_max_cells(max_cells: usize) -> Self {
        Self {
            max_cells,
            max_input_bytes: 32 * 1024 * 1024,
            max_field_bytes: 4 * 1024 * 1024,
        }
    }
}

pub trait ClipboardSink {
    fn write_str(&mut self, s: &str) -> Result<(), CapacityError>;

    /// Optional checkpoint for atomic row rollback (implemented by [`BoundedStringSink`]).
    fn checkpoint(&self) -> Option<usize> {
        None
    }

    /// Rolls back to a checkpoint returned by [`Self::checkpoint`] on row-level failure.
    fn rollback(&mut self, _mark: usize) {}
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

    fn checkpoint(&self) -> Option<usize> {
        Some(self.output.len())
    }

    fn rollback(&mut self, mark: usize) {
        self.output.truncate(mark);
    }
}

/// Zero-allocation `core::fmt::Write` bridge forwarding directly to a [`ClipboardSink`]
/// so arbitrary scalar values (including 309-digit `f64::MAX`) stream losslessly and
/// propagate capacity errors for row-atomic rollback.
struct SinkFmtAdapter<'a> {
    sink: &'a mut dyn ClipboardSink,
    err: Option<CapacityError>,
}

impl core::fmt::Write for SinkFmtAdapter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if self.err.is_some() {
            return Err(core::fmt::Error);
        }
        if let Err(err) = self.sink.write_str(s) {
            self.err = Some(err);
            return Err(core::fmt::Error);
        }
        Ok(())
    }
}

fn write_display_streaming<T: core::fmt::Display>(
    value: &T,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    let mut adapter = SinkFmtAdapter { sink, err: None };
    match write!(&mut adapter, "{value}") {
        Ok(()) => Ok(()),
        Err(_) => Err(adapter
            .err
            .map_or(GridError::InvalidInput, GridError::Capacity)),
    }
}

pub fn encode_tsv_row(
    cells: &[CellValue<'_>],
    dialect: TsvDialect,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    let mark = sink.checkpoint();
    let res = encode_delimited_row(cells, b'\t', matches!(dialect, TsvDialect::Quoted), sink);
    if res.is_err()
        && let Some(m) = mark
    {
        sink.rollback(m);
    }
    res
}

pub fn encode_csv_row(
    cells: &[CellValue<'_>],
    crlf: bool,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    let mark = sink.checkpoint();
    let res = encode_delimited_row(cells, b',', true, sink).and_then(|()| {
        sink.write_str(if crlf { "\r\n" } else { "\n" })
            .map_err(GridError::Capacity)
    });
    if res.is_err()
        && let Some(m) = mark
    {
        sink.rollback(m);
    }
    res
}

fn cell_is_empty(cell: CellValue<'_>) -> bool {
    match cell {
        CellValue::Null => true,
        CellValue::Text(s) => s.is_empty(),
        CellValue::Bytes(b) => b.is_empty(),
        CellValue::Bool(_)
        | CellValue::Int(_)
        | CellValue::UInt(_)
        | CellValue::Float(_)
        | CellValue::Custom(_) => false,
    }
}

fn encode_delimited_row(
    cells: &[CellValue<'_>],
    delimiter: u8,
    quote_special: bool,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    if !quote_special {
        for &cell in cells {
            if let CellValue::Text(text) = cell
                && text
                    .as_bytes()
                    .iter()
                    .any(|&byte| byte == delimiter || byte == b'\n' || byte == b'\r')
            {
                return Err(GridError::InvalidInput);
            }
        }
    }

    let single_cell = cells.len() == 1;
    let delim_str = if delimiter == b'\t' { "\t" } else { "," };

    for (index, &cell) in cells.iter().enumerate() {
        if index != 0 {
            sink.write_str(delim_str).map_err(GridError::Capacity)?;
        }
        match cell {
            CellValue::Null => {
                if quote_special && single_cell {
                    sink.write_str("\"\"").map_err(GridError::Capacity)?;
                }
            }
            CellValue::Text(text) => {
                let starts_with_bom = index == 0 && text.starts_with('\u{feff}');
                let needs_quotes = quote_special
                    && (starts_with_bom
                        || (single_cell && cell_is_empty(cell))
                        || text.as_bytes().iter().any(|&byte| {
                            byte == delimiter || byte == b'\n' || byte == b'\r' || byte == b'"'
                        }));
                write_text_field(text, needs_quotes, sink)?;
            }
            CellValue::Bytes(bytes) => {
                if bytes.is_empty() && quote_special && single_cell {
                    sink.write_str("\"\"").map_err(GridError::Capacity)?;
                } else {
                    write_hex_streaming(bytes, sink)?;
                }
            }
            CellValue::Bool(v) => write_display_streaming(&v, sink)?,
            CellValue::Int(v) => write_display_streaming(&v, sink)?,
            CellValue::UInt(v) | CellValue::Custom(v) => write_display_streaming(&v, sink)?,
            CellValue::Float(v) => write_display_streaming(&v, sink)?,
        }
    }
    Ok(())
}

fn write_text_field(
    text: &str,
    needs_quotes: bool,
    sink: &mut dyn ClipboardSink,
) -> Result<(), GridError> {
    if !needs_quotes {
        return sink.write_str(text).map_err(GridError::Capacity);
    }
    sink.write_str("\"").map_err(GridError::Capacity)?;
    let mut start = 0;
    for (offset, character) in text.char_indices() {
        if character == '"' {
            if offset > start {
                sink.write_str(&text[start..offset])
                    .map_err(GridError::Capacity)?;
            }
            sink.write_str("\"\"").map_err(GridError::Capacity)?;
            start = offset + character.len_utf8();
        }
    }
    if start < text.len() {
        sink.write_str(&text[start..])
            .map_err(GridError::Capacity)?;
    }
    sink.write_str("\"").map_err(GridError::Capacity)
}

fn write_hex_streaming(bytes: &[u8], sink: &mut dyn ClipboardSink) -> Result<(), GridError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut chunk_buf = [0_u8; 64];
    for chunk in bytes.chunks(32) {
        let mut pos = 0;
        for &byte in chunk {
            chunk_buf[pos] = HEX[(byte >> 4) as usize];
            chunk_buf[pos + 1] = HEX[(byte & 0x0f) as usize];
            pos += 2;
        }
        let s = core::str::from_utf8(&chunk_buf[..pos]).expect("ASCII hex");
        sink.write_str(s).map_err(GridError::Capacity)?;
    }
    Ok(())
}

pub fn parse_tsv(
    input: &str,
    dialect: TsvDialect,
    max_cells: usize,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_tsv_bounded(input, dialect, ParseLimits::with_max_cells(max_cells))
}

pub fn parse_tsv_bounded(
    input: &str,
    dialect: TsvDialect,
    limits: ParseLimits,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_delimited(input, b'\t', matches!(dialect, TsvDialect::Quoted), limits)
}

pub fn parse_csv(input: &str, max_cells: usize) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_csv_bounded(input, ParseLimits::with_max_cells(max_cells))
}

pub fn parse_csv_bounded(
    input: &str,
    limits: ParseLimits,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    parse_delimited(input, b',', true, limits)
}

fn push_char_bounded(
    field: &mut String,
    ch: char,
    max_field_bytes: usize,
) -> Result<(), GridError> {
    let required = field.len().saturating_add(ch.len_utf8());
    if required > max_field_bytes {
        return Err(GridError::Capacity(CapacityError {
            kind: CapacityKind::ClipboardBytes,
            required,
            available: max_field_bytes,
        }));
    }
    field.push(ch);
    Ok(())
}

fn ensure_cell_slot(total_cells: usize, max_cells: usize) -> Result<(), GridError> {
    let required = total_cells.saturating_add(1);
    if required > max_cells {
        return Err(GridError::Capacity(CapacityError {
            kind: CapacityKind::ClipboardCells,
            required,
            available: max_cells,
        }));
    }
    Ok(())
}

fn parse_delimited(
    input: &str,
    delimiter: u8,
    allow_quotes: bool,
    limits: ParseLimits,
) -> Result<Vec<Vec<Box<str>>>, GridError> {
    if input.len() > limits.max_input_bytes {
        return Err(GridError::Capacity(CapacityError {
            kind: CapacityKind::ClipboardBytes,
            required: input.len(),
            available: limits.max_input_bytes,
        }));
    }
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
        if !field_started {
            ensure_cell_slot(total_cells, limits.max_cells)?;
        }
        if in_quotes {
            if bytes[index] == b'"' {
                if bytes.get(index + 1) == Some(&b'"') {
                    push_char_bounded(&mut field, '"', limits.max_field_bytes)?;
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
                push_char_bounded(&mut field, character, limits.max_field_bytes)?;
                index += character.len_utf8();
            }
            ended_with_newline = false;
            continue;
        }

        if after_quote {
            if bytes[index] == delimiter {
                push_cell(&mut row, &mut field, &mut total_cells, limits.max_cells)?;
                after_quote = false;
                field_started = false;
                index += 1;
                ended_with_newline = false;
                continue;
            }
            if let Some(length) = newline_len(bytes, index) {
                push_cell(&mut row, &mut field, &mut total_cells, limits.max_cells)?;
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
            push_cell(&mut row, &mut field, &mut total_cells, limits.max_cells)?;
            field_started = false;
            index += 1;
            ended_with_newline = false;
            continue;
        }
        if let Some(length) = newline_len(bytes, index) {
            push_cell(&mut row, &mut field, &mut total_cells, limits.max_cells)?;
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
        push_char_bounded(&mut field, character, limits.max_field_bytes)?;
        field_started = true;
        index += character.len_utf8();
        ended_with_newline = false;
    }

    if in_quotes {
        return Err(GridError::InvalidInput);
    }
    if !ended_with_newline || !row.is_empty() || !field.is_empty() || field_started {
        push_cell(&mut row, &mut field, &mut total_cells, limits.max_cells)?;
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
    ensure_cell_slot(*total_cells, max_cells)?;
    row.push(core::mem::take(field).into_boxed_str());
    *total_cells += 1;
    Ok(())
}

pub(crate) fn export_view_range<F>(
    prepared: &PreparedView,
    solved: &SolvedColumns,
    direction: crate::units::LayoutDirection,
    source: &dyn DataSource,
    range: CellRange,
    sink: &mut dyn ClipboardSink,
    mut write_row: F,
) -> Result<(), GridError>
where
    F: FnMut(&[CellValue<'_>], &mut dyn ClipboardSink, bool) -> Result<(), GridError>,
{
    if range.is_empty() {
        return Ok(());
    }
    let col_end = (range.col_end as usize).min(solved.cols.len());
    let col_start = (range.col_start as usize).min(col_end);
    let row_end = range.row_end.min(prepared.row_count());
    let row_start = range.row_start.min(row_end);
    if col_start >= col_end || row_start >= row_end {
        return Ok(());
    }
    let mut scratch: Vec<CellValue<'_>> = Vec::with_capacity(col_end - col_start);
    for rank in row_start..row_end {
        scratch.clear();
        let info = prepared
            .row_info(ViewRank(rank), Some(source))
            .ok_or(GridError::IncompleteRead)?;
        match info.key {
            DisplayKey::Gap { .. } => return Err(GridError::IncompleteRead),
            DisplayKey::Group(_) | DisplayKey::Summary(_) => {
                scratch.resize(col_end - col_start, CellValue::Null);
            }
            DisplayKey::Data(_) => {
                let row = info.row.ok_or(GridError::IncompleteRead)?;
                for visual in col_start..col_end {
                    let display = solved
                        .visual_to_display(visual, direction)
                        .expect("visual column in range");
                    let Read::Value(cell) = source.cell(row, solved.cols[display].field) else {
                        return Err(GridError::IncompleteRead);
                    };
                    scratch.push(cell);
                }
            }
        }
        write_row(&scratch, sink, rank + 1 == row_end)?;
    }
    Ok(())
}

/// How a paste advances when its visual destination is a group header or an external summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyntheticRowPastePolicy {
    #[default]
    Reject,
    SkipRowKeepInput,
    SkipRowConsumeInput,
}

#[derive(Clone, Copy)]
pub(crate) struct PasteView<'a> {
    pub(crate) prepared: &'a PreparedView,
    pub(crate) solved: &'a SolvedColumns,
    pub(crate) columns: &'a [ColumnDef],
    pub(crate) direction: crate::units::LayoutDirection,
}

pub(crate) fn plan_view_paste_patches(
    view: PasteView<'_>,
    source: &dyn DataSource,
    anchor: (ViewRank, u32),
    grid_cells: &[Vec<Box<str>>],
    policy: DuplicateTargetPolicy,
    synthetic: SyntheticRowPastePolicy,
    mut convert: impl FnMut(crate::ColId, crate::FieldId, &str) -> Option<OwnedValue>,
) -> Result<Vec<CellPatch>, GridError> {
    view.prepared.validate_lease(source)?;
    let (anchor_rank, anchor_visual_col) = anchor;
    let caps = source.capabilities();
    if !caps.revisioned_write {
        return Err(PlanError::UnsupportedAtomicBatchWrite.into());
    }
    let mut patches = Vec::new();
    let mut input = grid_cells.iter().peekable();
    for rank in anchor_rank.0..view.prepared.row_count() {
        if input.peek().is_none() {
            break;
        }
        let Some(info) = view.prepared.row_info(ViewRank(rank), Some(source)) else {
            return Err(GridError::IncompleteRead);
        };
        match info.key {
            DisplayKey::Gap { .. } => return Err(GridError::IncompleteRead),
            DisplayKey::Group(_) | DisplayKey::Summary(_) => {
                match synthetic {
                    SyntheticRowPastePolicy::Reject => return Err(GridError::InvalidInput),
                    SyntheticRowPastePolicy::SkipRowKeepInput => {}
                    SyntheticRowPastePolicy::SkipRowConsumeInput => {
                        input.next();
                    }
                }
                continue;
            }
            DisplayKey::Data(_) => {}
        }
        let Some(row_id) = info.row else {
            return Err(GridError::IncompleteRead);
        };
        let row_vals = input.next().expect("nonempty input");
        for (offset, text) in row_vals.iter().enumerate() {
            let Some(col_idx) = (anchor_visual_col as usize)
                .checked_add(offset)
                .and_then(|visual| view.solved.visual_to_display(visual, view.direction))
            else {
                break;
            };
            let solved_col = view.solved.cols[col_idx];
            let editable = view.columns[solved_col.schema_index]
                .flags
                .contains(ColumnFlags::EDITABLE);
            if !editable {
                continue;
            }
            let Some(after) = convert(solved_col.col_id, solved_col.field, text) else {
                continue;
            };
            let Read::Value(version) = source.field_version(row_id, solved_col.field) else {
                return Err(GridError::IncompleteRead);
            };
            let Read::Value(before_cell) = source.cell(row_id, solved_col.field) else {
                return Err(GridError::IncompleteRead);
            };
            patches.push(CellPatch {
                target: WriteTarget {
                    source: source.source_id(),
                    row: row_id,
                    field: solved_col.field,
                    expected_version: version,
                },
                before: before_cell.to_owned_value(),
                after,
            });
        }
    }
    let deduped = dedup_batch_patches(patches, policy)?;
    if deduped.len() > 1 && !caps.atomic_batch_write {
        return Err(PlanError::UnsupportedAtomicBatchWrite.into());
    }
    Ok(deduped)
}

#[cfg(test)]
mod tests {
    use alloc::{format, string::String, vec};

    use super::*;

    #[test]
    fn quoted_tsv_round_trips_tabs_newlines_quotes_bom_and_single_empty_cell() {
        let cells = [
            CellValue::Text("\u{feff}leading_bom"),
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
                Box::from("\u{feff}leading_bom"),
                Box::from("a\tb\nc\r\"d"),
                Box::from("")
            ]]
        );

        // Single empty row losslessly round-trips under Quoted TSV (P1-29).
        let mut empty_row_sink = BoundedStringSink::new(64);
        encode_tsv_row(
            &[CellValue::Text("a")],
            TsvDialect::Quoted,
            &mut empty_row_sink,
        )
        .unwrap();
        empty_row_sink.write_str("\n").unwrap();
        encode_tsv_row(
            &[CellValue::Text("")],
            TsvDialect::Quoted,
            &mut empty_row_sink,
        )
        .unwrap();
        assert_eq!(
            parse_tsv(empty_row_sink.as_str(), TsvDialect::Quoted, 10).unwrap(),
            vec![vec![Box::from("a")], vec![Box::from("")]]
        );
    }

    #[test]
    fn csv_supports_crlf_multiline_quotes_and_row_atomic_rollback() {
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

        // Row-level rollback on BoundedStringSink leaves zero truncated residue (P2-09).
        let mut tight = BoundedStringSink::new(2);
        let err = encode_csv_row(
            &[CellValue::Text("a"), CellValue::Text("b")],
            true,
            &mut tight,
        );
        assert!(matches!(err, Err(GridError::Capacity(_))));
        assert_eq!(tight.as_str(), "");
    }

    #[test]
    fn streaming_bytes_and_bounded_parse_limits_enforce_caps() {
        // Large Bytes slice into a tiny sink fails immediately without formatting the full buffer (P1-28).
        let big = vec![0xab_u8; 1024];
        let mut tiny = BoundedStringSink::new(16);
        assert!(matches!(
            encode_tsv_row(&[CellValue::Bytes(&big)], TsvDialect::Plain, &mut tiny),
            Err(GridError::Capacity(CapacityError {
                kind: CapacityKind::ClipboardBytes,
                ..
            }))
        ));
        assert_eq!(tiny.as_str(), "");

        // max_cells=0 rejects immediately with ClipboardCells (P2-09/P2-10).
        assert!(matches!(
            parse_csv("hello", 0),
            Err(GridError::Capacity(CapacityError {
                kind: CapacityKind::ClipboardCells,
                ..
            }))
        ));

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
    }

    #[test]
    fn scalar_formatting_streams_f64_max_losslessly_and_rolls_back_on_capacity() {
        // P2-A: f64::MAX is 309 decimal digits (>64 bytes); must stream losslessly.
        let mut sink = BoundedStringSink::new(1024);
        encode_csv_row(
            &[CellValue::Float(f64::MAX), CellValue::Int(42)],
            false,
            &mut sink,
        )
        .unwrap();
        let parsed = parse_csv(sink.as_str(), 10).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0][0].as_ref(), format!("{}", f64::MAX));
        assert_eq!(parsed[0][1].as_ref(), "42");

        // Tight sink must return CapacityError AND roll back the entire partial row!
        let mut tight = BoundedStringSink::new(100);
        tight.write_str("kept\n").unwrap();
        assert!(matches!(
            encode_csv_row(&[CellValue::Float(f64::MAX)], false, &mut tight),
            Err(GridError::Capacity(CapacityError {
                kind: CapacityKind::ClipboardBytes,
                ..
            }))
        ));
        assert_eq!(tight.as_str(), "kept\n");
    }
}
