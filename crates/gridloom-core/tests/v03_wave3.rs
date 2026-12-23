//! Wave 3 host transaction, selection and navigation contracts.
use gridloom_core::*;

#[path = "v03_wave3/editing.rs"]
mod editing;
#[path = "v03_wave3/navigation.rs"]
mod navigation;
#[path = "v03_wave3/selection.rs"]
mod selection_tests;

#[path = "support/interaction.rs"]
mod fixture;
use fixture::*;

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
