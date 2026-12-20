//! Prepending must move the scroll offset before the first frame paints.
//! Track the first retained row relative to the start of the column. A
//! simultaneous live append at the other end must not affect this distance.
use gpui_kit::{
    AnyElement, App, Bounds, Element, ElementId, Entity, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, ScrollHandle, Styled as _, Window, canvas,
    component::text::TextViewState, px,
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Default)]
pub(super) struct Anchor(Rc<Cell<Option<(i64, Pixels)>>>);

impl Anchor {
    pub(super) fn prepend(&self, id: i64) {
        self.0.set(Some((id, px(0.))));
    }

    pub(super) fn markers(&self) -> Markers {
        Markers {
            anchor: self.clone(),
            first: None,
            retained: None,
        }
    }
}

type Position = Rc<Cell<Option<LayoutId>>>;

pub(super) struct Markers {
    anchor: Anchor,
    first: Option<Position>,
    retained: Option<Position>,
}

impl Markers {
    pub(super) fn track(&mut self, id: i64, row: impl IntoElement) -> AnyElement {
        let row = row.into_any_element();
        let Some((start, _)) = self.anchor.0.get() else {
            return row;
        };
        let slot = if self.first.is_none() {
            &mut self.first
        } else if id >= start && self.retained.is_none() {
            &mut self.retained
        } else {
            return row;
        };
        let position = Position::default();
        *slot = Some(position.clone());
        Measured { row, position }.into_any_element()
    }

    pub(super) fn adjust(
        self,
        handle: &ScrollHandle,
        texts: &[Entity<TextViewState>],
    ) -> Option<impl IntoElement + use<>> {
        let (Some(first), Some(retained)) = (self.first, self.retained) else {
            self.anchor.0.set(None);
            return None;
        };
        let handle = handle.clone();
        let texts = texts.to_vec();
        Some(
            canvas(
                move |_, window, cx| {
                    let (Some((id, old)), Some(first), Some(retained)) =
                        (self.anchor.0.get(), first.get(), retained.get())
                    else {
                        return;
                    };
                    let distance =
                        window.layout_bounds(retained).top() - window.layout_bounds(first).top();
                    let mut offset = handle.offset();
                    offset.y += old - distance;
                    handle.set_offset(offset);
                    // Large Markdown documents grow after the initial layout.
                    self.anchor.0.set(
                        texts
                            .iter()
                            .any(|text| text.read(cx).is_parsing())
                            .then_some((id, distance)),
                    );
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        )
    }
}

// Expose this frame's Taffy position to the canvas preceding the scroll
// area. on_children_prepainted would correct a frame too late.
struct Measured {
    row: AnyElement,
    position: Position,
}

impl Element for Measured {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let id = self.row.request_layout(window, cx);
        self.position.set(Some(id));
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.row.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.row.paint(window, cx);
    }
}
