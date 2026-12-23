//! Wave 3 host transaction, selection and navigation contracts.
use gridloom_core::*;

#[path = "v03_wave3/editing.rs"]
mod editing;
#[path = "v03_wave3/navigation.rs"]
mod navigation;
#[path = "v03_wave3/selection.rs"]
mod selection_tests;

const PX: u32 = SUBPX_PER_PX;
const SOURCE: SourceId = SourceId(17);
#[derive(Clone)]
struct Rows {
    id: SourceId,
    rev: u64,
    n: u64,
    tree: bool,
}

impl Default for Rows {
    fn default() -> Self {
        Self {
            id: SOURCE,
            rev: 1,
            n: 24,
            tree: false,
        }
    }
}

impl DataSource for Rows {
    fn source_id(&self) -> SourceId {
        self.id
    }

    fn revision(&self) -> u64 {
        self.rev
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }

    fn count(&self) -> Count {
        Count::Exact(self.n)
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0.checked_sub(1).filter(|i| *i < self.n)
    }

    fn row_at(&self, i: u64) -> Read<RowId> {
        if i < self.n {
            Read::Value(RowId(i + 1))
        } else {
            Read::Missing
        }
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.locate_row(row)
            .map_or(Read::Missing, |i| Read::Value(RecordVersion(10 + i)))
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.locate_row(row).map_or(Read::Missing, |i| {
            Read::Value(CellValue::UInt(if field.0 == 0 { i / 8 } else { i }))
        })
    }

    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        self.tree.then_some(self)
    }
}
// Two branches share row 3. Its two occurrences have distinct parents.
impl TreeTopologySource for Rows {
    fn topology_revision(&self) -> u64 {
        self.rev
    }

    fn occurrence_count(&self) -> Count {
        Count::Exact(5)
    }

    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.node(OccurrenceId(1 + u64::from(slot)))
    }

    fn root_count(&self) -> Count {
        Count::Exact(1)
    }

    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        if index == 0 {
            self.node(OccurrenceId(1))
        } else {
            Read::Missing
        }
    }

    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(match parent.0 {
            1 => 2,
            2 | 4 => 1,
            _ => 0,
        })
    }

    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        match (parent.0, index) {
            (1, 0) => self.node(OccurrenceId(2)),
            (1, 1) => self.node(OccurrenceId(4)),
            (2 | 4, 0) => self.node(OccurrenceId(parent.0 + 1)),
            _ => Read::Missing,
        }
    }

    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        let (row, parent, sibling_rank) = match occurrence.0 {
            1 => (1, None, 0),
            2 => (2, Some(1), 0),
            3 => (3, Some(2), 0),
            4 => (4, Some(1), 1),
            5 => (3, Some(4), 0),
            _ => return Read::Missing,
        };
        Read::Value(TreeNodeMeta {
            occurrence,
            row: RowId(row),
            parent: parent.map(OccurrenceId),
            sibling_rank,
            has_children: matches!(occurrence.0, 1 | 2 | 4),
            child_coverage: SubtreeCoverage::Complete,
        })
    }
}

fn tree() -> Rows {
    Rows {
        tree: true,
        n: 4,
        ..Rows::default()
    }
}

fn column(i: u32) -> ColumnDef {
    ColumnDef {
        id: ColId(i),
        field: FieldId(i),
        width: WidthPolicy::Fixed(80 * PX),
        min_subpx: PX,
        max_subpx: 500 * PX,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::EDITABLE
            | ColumnFlags::SORTABLE
            | if i == 0 {
                ColumnFlags::TREE_PRIMARY
            } else {
                ColumnFlags::NONE
            },
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }
}

fn prepare(grid: &mut GridEngine, data: &Rows) {
    grid.prepare(data, &mut EffectQueue::new(16)).unwrap();
}

fn grid(data: &Rows) -> GridEngine {
    let mut g = GridEngine::new((0..3).map(column).collect(), 20 * PX).unwrap();
    g.set_viewport(Viewport {
        width_subpx: 160 * PX,
        height_subpx: 100 * PX,
        header_row_height_subpx: 20 * PX,
        ..Viewport::default()
    })
    .unwrap();
    prepare(&mut g, data);
    g
}

fn cell(row: u64, col: u32) -> FocusTarget {
    FocusTarget::Cell {
        key: DisplayKey::Data(OccurrenceId(row)),
        col: ColId(col),
    }
}

fn key(key: KeyCode) -> Input<'static> {
    Input::KeyDown {
        key,
        modifiers: Modifiers::NONE,
        ime_composing: false,
    }
}

fn dispatch(g: &mut GridEngine, input: Input<'_>) -> Vec<Effect> {
    let mut q = EffectQueue::new(16);
    g.reduce(input, HitHint::Empty, &mut q).unwrap();
    q.as_slice().to_vec()
}

fn down(click_count: u8) -> Input<'static> {
    Input::PointerDown {
        pointer: PointerId(1),
        x_subpx: 30 * 64,
        y_subpx: 30 * 64,
        modifiers: Modifiers::NONE,
        button: PointerButton::Primary,
        click_count,
    }
}

fn hit(g: &GridEngine, data: &Rows, x: i32, y: i32) -> HitHint {
    let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    let snap = g.project_into(&mut buf).unwrap();
    g.hit_hint_for(data, &snap, x, y).unwrap()
}
