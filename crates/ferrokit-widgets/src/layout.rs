// SPDX-License-Identifier: MIT OR Apache-2.0
//! Box and grid layout containers, spacer items, and layout trait.

use crate::layout_engine::{
    ItemLimits, LAYOUT_SIZE_MAX, TrackConstraint, alignment_rect, compute_expanding_limit,
    distribute_multi_box, find_size, init_empty_multi_box, item_expanding,
    item_has_height_for_width, item_height_for_width, item_is_empty, item_minimum_size,
    item_set_geometry_with, item_size_hint, setup_spacings, solve_track_distribution,
};
use crate::size_policy::Policy;
use crate::widget::{EmptyWidget, Widget, WidgetRef};
use ferrokit_gui::application::GuiApplication;
use ferrokit_gui::geometry::primitives::{Margins, Rect, Size};
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;

/// Orientation of a [`BoxLayout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    TopToBottom,
    LeftToRight,
}

pub use ferrokit_gui::Alignment;

/// Constraint governing how a layout interacts with its host widget's size bounds.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeConstraint {
    #[default]
    SetDefaultConstraint,
    SetNoConstraint,
    SetMinimumSize,
    SetFixedSize,
    SetMaximumSize,
    SetMinAndMaxSize,
}

/// Blank space item participating in layout distribution according to its size policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpacerItem {
    pub width: i32,
    pub height: i32,
    pub horizontal: Policy,
    pub vertical: Policy,
}

impl SpacerItem {
    /// Creates a new spacer item with the given base dimensions and axis policies.
    pub const fn new(width: i32, height: i32, horizontal: Policy, vertical: Policy) -> Self {
        Self {
            width,
            height,
            horizontal,
            vertical,
        }
    }

    /// Returns the preferred size of the spacer.
    pub fn size_hint(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// Returns the minimum size, collapsing an axis to `0` if its policy allows shrinking.
    pub fn minimum_size(&self) -> Size {
        Size::new(
            if self.horizontal.can_shrink() {
                0
            } else {
                self.width
            },
            if self.vertical.can_shrink() {
                0
            } else {
                self.height
            },
        )
    }

    /// Returns the maximum size, expanding an axis to [`LAYOUT_SIZE_MAX`] if its policy allows growing.
    pub fn maximum_size(&self) -> Size {
        Size::new(
            if self.horizontal.can_grow() {
                LAYOUT_SIZE_MAX
            } else {
                self.width
            },
            if self.vertical.can_grow() {
                LAYOUT_SIZE_MAX
            } else {
                self.height
            },
        )
    }

    /// Returns whether each axis requests expansion beyond its size hint.
    pub fn expanding_directions(&self) -> (bool, bool) {
        let exp = |p: Policy| matches!(p, Policy::Expanding | Policy::MinimumExpanding);
        (exp(self.horizontal), exp(self.vertical))
    }
}

/// Entry managed by a [`BoxLayout`].
pub struct LayoutItem {
    pub widget: WidgetRef,
    pub stretch: u32,
    pub alignment: Alignment,
    pub spacer: Option<SpacerItem>,
    pub nested: bool,
}

fn box_item_hfw(item: &LayoutItem, width: i32) -> i32 {
    if let Some(spacer) = &item.spacer {
        return spacer.size_hint().height;
    }
    let w = item.widget.borrow();
    if item_has_height_for_width(&**w) {
        item_height_for_width(&**w, width)
    } else {
        item_size_hint(&**w).height
    }
}

fn set_nested_layout_geometry(holder: &WidgetRef) {
    let w = holder.borrow();
    let rect = w.geometry();
    if let Some(mut child) = w.layout_ref_mut() {
        child.set_geometry(Rect::new(0, 0, rect.width, rect.height));
    }
}

fn entry_is_empty(widget: &WidgetRef, nested: bool) -> bool {
    if nested {
        widget
            .borrow_mut()
            .layout_ref_mut()
            .is_none_or(|inner| inner.is_empty())
    } else {
        item_is_empty(&**widget.borrow())
    }
}

fn items_busy<'a>(mut widgets: impl Iterator<Item = &'a WidgetRef>) -> bool {
    widgets.any(|w| w.try_borrow().is_err())
}

/// Common interface for layout managers that position child widgets and nested layouts.
pub trait Layout: 'static {
    fn geometry(&self) -> Rect;
    fn set_geometry(&mut self, rect: Rect);
    fn add_widget(&mut self, widget: WidgetRef);
    fn set_alignment(&mut self, widget: &WidgetRef, alignment: Alignment) -> bool;

    fn widgets(&self) -> Vec<WidgetRef> {
        Vec::new()
    }

    fn as_any(&self) -> &dyn std::any::Any;
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    fn count(&self) -> usize {
        self.widgets().len()
    }

    fn item_at(&self, index: usize) -> Option<WidgetRef> {
        self.widgets().into_iter().nth(index)
    }

    fn take_at(&mut self, _index: usize) -> Option<WidgetRef> {
        None
    }

    fn set_margins(&mut self, margins: Margins);
    fn margins(&self) -> Margins;
    fn set_default_margin(&mut self, _margin: i32) {}
    fn set_nested(&mut self) {}
    fn is_nested(&self) -> bool;
    fn set_spacing(&mut self, spacing: i32);
    fn spacing(&self) -> i32;

    fn alignment(&self) -> Alignment {
        Alignment::NONE
    }

    fn set_layout_alignment(&mut self, _alignment: Alignment) {}
    fn set_smart_spacing(&mut self, _spacing: i32) {}

    fn size_hint(&self) -> Size;
    fn minimum_size(&self) -> Size;

    fn maximum_size(&self) -> Size {
        Size::new(LAYOUT_SIZE_MAX, LAYOUT_SIZE_MAX)
    }

    fn expanding_directions(&self) -> (bool, bool);

    fn has_height_for_width(&self) -> bool {
        false
    }

    fn is_empty(&self) -> bool {
        false
    }

    fn height_for_width(&self, _width: i32) -> i32 {
        -1
    }

    fn minimum_height_for_width(&self, width: i32) -> i32 {
        self.height_for_width(width)
    }

    fn invalidate(&mut self);

    fn is_dirty(&self) -> bool {
        true
    }

    fn activate(&mut self);

    fn update_layout(&mut self) {
        self.invalidate();
        self.activate();
    }

    fn size_constraint(&self) -> SizeConstraint;
    fn set_size_constraint(&mut self, constraint: SizeConstraint);
}

#[derive(Clone)]
struct BoxGeom {
    chain: Vec<TrackConstraint>,
    limits: Vec<ItemLimits>,
    min: Size,
    max: Size,
    hint: Size,
    expanding: (bool, bool),
    has_hfw: bool,
}

/// Linear layout arranging widgets and spacers horizontally or vertically.
pub struct BoxLayout {
    direction: Direction,
    geometry: Rect,
    margins: Margins,
    margins_explicit: bool,
    spacing: i32,
    smart_spacing: i32,
    alignment: Alignment,
    items: Vec<LayoutItem>,
    metric_dirty: Cell<bool>,
    needs_activation: Cell<bool>,
    size_constraint: SizeConstraint,
    nested: bool,
    geom_cache: RefCell<Option<BoxGeom>>,
}

impl BoxLayout {
    /// Creates a new box layout with the specified flow direction.
    pub fn new(direction: Direction) -> Self {
        Self {
            direction,
            geometry: Rect::new(0, 0, 0, 0),
            margins: Margins::new(0, 0, 0, 0),
            margins_explicit: false,
            spacing: -1,
            smart_spacing: -1,
            alignment: Alignment::NONE,
            items: Vec::new(),
            metric_dirty: Cell::new(true),
            needs_activation: Cell::new(true),
            size_constraint: SizeConstraint::SetDefaultConstraint,
            nested: false,
            geom_cache: RefCell::new(None),
        }
    }

    /// Creates a left-to-right horizontal box layout.
    pub fn horizontal() -> Self {
        Self::new(Direction::LeftToRight)
    }

    /// Creates a top-to-bottom vertical box layout.
    pub fn vertical() -> Self {
        Self::new(Direction::TopToBottom)
    }

    /// Returns the layout flow direction.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Changes the layout flow direction and triggers a relayout.
    pub fn set_direction(&mut self, direction: Direction) {
        if self.direction != direction {
            self.direction = direction;
            self.update_layout();
        }
    }

    /// Returns the number of items (widgets, nested layouts, and spacers) in this layout.
    pub fn count(&self) -> usize {
        self.items.len()
    }

    fn spacing_value(&self) -> i32 {
        if self.spacing >= 0 {
            self.spacing
        } else {
            self.smart_spacing
        }
    }

    fn gap(&self) -> i32 {
        self.spacing_value().max(0)
    }

    fn propagate_smart_spacing(&mut self) {
        let sv = self.spacing_value();
        for item in &self.items {
            if item.nested
                && let Some(mut child) = item.widget.borrow_mut().layout_ref_mut()
            {
                child.set_smart_spacing(sv);
            }
        }
    }

    fn insert_item(&mut self, index: usize, item: LayoutItem) {
        let clamped = index.min(self.items.len());
        self.items.insert(clamped, item);
        self.update_layout();
    }

    /// Inserts a widget at `index` with the given stretch factor.
    pub fn insert_widget(&mut self, index: usize, widget: WidgetRef, stretch: u32) {
        self.insert_item(
            index,
            LayoutItem {
                widget,
                stretch,
                alignment: Alignment::NONE,
                spacer: None,
                nested: false,
            },
        );
    }

    /// Appends a widget with the given stretch factor and alignment.
    pub fn add_widget_aligned(&mut self, widget: WidgetRef, stretch: u32, alignment: Alignment) {
        self.insert_item(
            self.items.len(),
            LayoutItem {
                widget,
                stretch,
                alignment,
                spacer: None,
                nested: false,
            },
        );
    }

    /// Removes and returns the item at `index`, if it exists.
    pub fn remove_widget(&mut self, index: usize) -> Option<WidgetRef> {
        if index < self.items.len() {
            let item = self.items.remove(index);
            self.update_layout();
            Some(item.widget)
        } else {
            None
        }
    }

    /// Appends a stretchable spacer with the given stretch factor.
    pub fn add_stretch(&mut self, stretch: u32) {
        self.insert_stretch(self.items.len(), stretch);
    }

    /// Appends a widget with the given stretch factor.
    pub fn add_widget_with_stretch(&mut self, widget: WidgetRef, stretch: u32) {
        self.insert_widget(self.items.len(), widget, stretch);
    }

    /// Wraps `layout` in a nested holder widget, appends it, and returns the holder reference.
    pub fn add_layout(&mut self, layout: Box<dyn Layout>, stretch: u32) -> WidgetRef {
        let mut holder = EmptyWidget::with_geometry(Rect::new(0, 0, 0, 0));
        holder.set_layout(layout);
        if let Some(mut child) = holder.layout_ref_mut() {
            child.set_nested();
            child.set_smart_spacing(self.spacing_value());
        }
        let widget: WidgetRef = Rc::new(RefCell::new(Box::new(holder)));
        self.insert_item(
            self.items.len(),
            LayoutItem {
                widget: Rc::clone(&widget),
                stretch,
                alignment: Alignment::NONE,
                spacer: None,
                nested: true,
            },
        );
        widget
    }

    /// Inserts a [`SpacerItem`] at `index`.
    pub fn insert_spacer_item(&mut self, index: usize, spacer: SpacerItem) {
        let widget: WidgetRef = Rc::new(RefCell::new(Box::new(EmptyWidget::with_geometry(
            Rect::new(0, 0, 0, 0),
        ))));
        self.insert_item(
            index,
            LayoutItem {
                widget,
                stretch: 0,
                alignment: Alignment::NONE,
                spacer: Some(spacer),
                nested: false,
            },
        );
    }

    /// Appends a [`SpacerItem`].
    pub fn add_spacer_item(&mut self, spacer: SpacerItem) {
        self.insert_spacer_item(self.items.len(), spacer);
    }

    /// Inserts a fixed-size spacing item along the main axis at `index`.
    pub fn insert_spacing(&mut self, index: usize, size: i32) {
        let spacer = if self.direction == Direction::LeftToRight {
            SpacerItem::new(size, 0, Policy::Fixed, Policy::Minimum)
        } else {
            SpacerItem::new(0, size, Policy::Minimum, Policy::Fixed)
        };
        self.insert_spacer_item(index, spacer);
    }

    /// Appends a fixed-size spacing item along the main axis.
    pub fn add_spacing(&mut self, size: i32) {
        self.insert_spacing(self.items.len(), size);
    }

    /// Inserts a stretchable spacer at `index` with the given stretch factor.
    pub fn insert_stretch(&mut self, index: usize, stretch: u32) {
        let spacer = if self.direction == Direction::LeftToRight {
            SpacerItem::new(0, 0, Policy::Expanding, Policy::Minimum)
        } else {
            SpacerItem::new(0, 0, Policy::Minimum, Policy::Expanding)
        };
        let widget: WidgetRef = Rc::new(RefCell::new(Box::new(EmptyWidget::with_geometry(
            Rect::new(0, 0, 0, 0),
        ))));
        self.insert_item(
            index,
            LayoutItem {
                widget,
                stretch,
                alignment: Alignment::NONE,
                spacer: Some(spacer),
                nested: false,
            },
        );
    }

    /// Sets the stretch factor for the given non-spacer widget, returning `true` if found.
    pub fn set_stretch_factor(&mut self, widget: &WidgetRef, stretch: u32) -> bool {
        for item in &mut self.items {
            if item.spacer.is_none() && Rc::ptr_eq(&item.widget, widget) {
                if item.stretch != stretch {
                    item.stretch = stretch;
                    self.update_layout();
                }
                return true;
            }
        }
        false
    }

    /// Sets the stretch factor for the item at `index`.
    pub fn set_stretch(&mut self, index: usize, stretch: u32) {
        if let Some(item) = self.items.get_mut(index)
            && item.stretch != stretch
        {
            item.stretch = stretch;
            self.update_layout();
        }
    }

    /// Returns the stretch factor for the item at `index`, if valid.
    pub fn stretch(&self, index: usize) -> Option<u32> {
        self.items.get(index).map(|item| item.stretch)
    }

    fn placed_rect(&self, geom: &BoxGeom) -> Rect {
        if self.alignment == Alignment::NONE {
            self.geometry
        } else {
            let hfw = |w: i32| self.height_for_width(w);
            alignment_rect(
                self.geometry,
                self.alignment,
                geom.hint,
                geom.max,
                geom.expanding,
                if geom.has_hfw { Some(&hfw) } else { None },
            )
        }
    }

    fn setup_geom(&self) -> BoxGeom {
        let horz = self.direction == Direction::LeftToRight;
        let transpose = |s: Size| -> (i32, i32) {
            if horz {
                (s.width, s.height)
            } else {
                (s.height, s.width)
            }
        };
        let transpose_exp = |e: (bool, bool)| -> (bool, bool) { if horz { e } else { (e.1, e.0) } };

        let n = self.items.len();
        let mut chain: Vec<TrackConstraint> = Vec::with_capacity(n);
        let mut limits_vec: Vec<ItemLimits> = Vec::with_capacity(n);
        let mut max_main: i64 = 0;
        let mut min_main: i32 = 0;
        let mut hint_main: i32 = 0;
        let mut max_cross: i32 = LAYOUT_SIZE_MAX;
        let mut min_cross: i32 = 0;
        let mut hint_cross: i32 = 0;
        let mut cross_exp = false;
        let mut main_exp = false;
        let mut has_hfw = false;
        let mut previous_non_empty: Option<usize> = None;

        for (i, item) in self.items.iter().enumerate() {
            let (empty, is_widget, policy_stretch, item_limits, min_s, max_s, hint_s, exp_s) =
                if let Some(spacer) = &item.spacer {
                    let s_max = spacer.maximum_size();
                    (
                        true,
                        false,
                        0,
                        ItemLimits {
                            item_max: s_max,
                            widget_min: Size::new(0, 0),
                            widget_max: s_max,
                            aligned_pref: Size::new(0, 0),
                        },
                        spacer.minimum_size(),
                        s_max,
                        spacer.size_hint(),
                        spacer.expanding_directions(),
                    )
                } else {
                    let empty = entry_is_empty(&item.widget, item.nested);
                    let w = item.widget.borrow();
                    let mut il = ItemLimits::of(&**w, item.alignment);
                    if item.nested
                        && let Some(inner) = w.layout_ref_mut()
                    {
                        il.item_max = inner.maximum_size();
                    }
                    if item_has_height_for_width(&**w) {
                        has_hfw = true;
                    }
                    let pol = w.size_policy();
                    let p_stretch = if horz {
                        pol.horizontal_stretch
                    } else {
                        pol.vertical_stretch
                    };
                    let min_s = item_minimum_size(&**w);
                    let max_s = il.item_max;
                    let hint_s = item_size_hint(&**w);
                    let exp_s = item_expanding(&**w, item.alignment);
                    (
                        empty,
                        true,
                        p_stretch as i32,
                        il,
                        min_s,
                        max_s,
                        hint_s,
                        exp_s,
                    )
                };

            let min = transpose(min_s);
            let max = transpose(max_s);
            let hint = transpose(hint_s);
            let exp = transpose_exp(exp_s);

            let mut spacing = 0;
            if !empty {
                if let Some(prev) = previous_non_empty {
                    spacing = self.gap();
                    chain[prev].spacing = spacing;
                }
                previous_non_empty = Some(i);
            }

            max_main += (spacing + max.0) as i64;
            min_main += spacing + min.0;
            hint_main += spacing + hint.0;
            if !(empty && is_widget) {
                let mut dummy = true;
                compute_expanding_limit(
                    &mut max_cross,
                    &mut cross_exp,
                    &mut dummy,
                    max.1,
                    exp.1,
                    empty,
                );
                main_exp = main_exp || exp.0 || item.stretch > 0;
            }
            min_cross = min_cross.max(min.1);
            hint_cross = hint_cross.max(hint.1);

            let expansive = exp.0 || item.stretch > 0;
            let stretch = if item.stretch > 0 {
                item.stretch as i32
            } else {
                policy_stretch
            };

            let mut tc = TrackConstraint::default();
            tc.init(stretch, min.0);
            tc.size_hint = hint.0;
            tc.maximum_size = max.0;
            tc.expansive = expansive;
            tc.empty = empty;
            tc.spacing = 0;
            chain.push(tc);
            limits_vec.push(item_limits);
        }

        let m = self.margins;
        let (extra_main, extra_cross) = if horz {
            (m.left + m.right, m.top + m.bottom)
        } else {
            (m.top + m.bottom, m.left + m.right)
        };

        let apply_margins = |min: i32, max: i64, hint: i32, extra: i32| -> (i32, i32, i32) {
            let max_bounded =
                (max.max(min as i64) + extra as i64).min(LAYOUT_SIZE_MAX as i64) as i32;
            let min_out = min + extra;
            let hint_out = hint
                .max(min)
                .min(max.max(min as i64).min(i32::MAX as i64) as i32)
                + extra;
            (min_out, max_bounded, hint_out)
        };

        let (min_m, max_m, hint_m) = apply_margins(min_main, max_main, hint_main, extra_main);
        let (min_c, max_c, hint_c) =
            apply_margins(min_cross, max_cross as i64, hint_cross, extra_cross);

        let (min, max, hint, expanding) = if horz {
            (
                Size::new(min_m, min_c),
                Size::new(max_m, max_c),
                Size::new(hint_m, hint_c),
                (main_exp, cross_exp),
            )
        } else {
            (
                Size::new(min_c, min_m),
                Size::new(max_c, max_m),
                Size::new(hint_c, hint_m),
                (cross_exp, main_exp),
            )
        };

        BoxGeom {
            chain,
            limits: limits_vec,
            min,
            max,
            hint,
            expanding,
            has_hfw,
        }
    }

    fn ensure_geom(&self) -> Ref<'_, BoxGeom> {
        if self.metric_dirty.get() || self.geom_cache.borrow().is_none() {
            let geom = self.setup_geom();
            *self.geom_cache.borrow_mut() = Some(geom);
            self.metric_dirty.set(false);
        }
        Ref::map(self.geom_cache.borrow(), |opt| opt.as_ref().unwrap())
    }

    fn calc_hfw(&self, geom: &BoxGeom, width: i32) -> i32 {
        let n = self.items.len();
        if self.direction == Direction::LeftToRight {
            let mut chain = geom.chain.clone();
            solve_track_distribution(&mut chain, 0, n, 0, width, -1);
            let mut h = 0;
            for (item, data) in self.items.iter().zip(chain.iter()) {
                h = h.max(box_item_hfw(item, data.size));
            }
            h
        } else {
            let mut h = 0;
            for (item, data) in self.items.iter().zip(geom.chain.iter()) {
                h += box_item_hfw(item, width) + data.spacing;
            }
            h
        }
    }
}

impl Layout for BoxLayout {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn geometry(&self) -> Rect {
        self.geometry
    }

    fn set_geometry(&mut self, rect: Rect) {
        if self.geometry == rect && !self.needs_activation.get() {
            return;
        }
        self.geometry = rect;
        self.needs_activation.set(true);
        self.activate();
    }

    fn add_widget(&mut self, widget: WidgetRef) {
        self.add_widget_with_stretch(widget, 0);
    }

    fn set_alignment(&mut self, widget: &WidgetRef, alignment: Alignment) -> bool {
        for item in &mut self.items {
            if item.spacer.is_none() && Rc::ptr_eq(&item.widget, widget) {
                if item.nested {
                    if let Some(mut child) = item.widget.borrow_mut().layout_ref_mut() {
                        child.set_layout_alignment(alignment);
                    }
                } else {
                    item.alignment = alignment;
                }
                self.update_layout();
                return true;
            }
        }
        false
    }

    fn widgets(&self) -> Vec<WidgetRef> {
        self.items.iter().map(|i| Rc::clone(&i.widget)).collect()
    }

    fn count(&self) -> usize {
        self.items.len()
    }

    fn item_at(&self, index: usize) -> Option<WidgetRef> {
        self.items.get(index).map(|i| Rc::clone(&i.widget))
    }

    fn take_at(&mut self, index: usize) -> Option<WidgetRef> {
        self.remove_widget(index)
    }

    fn set_margins(&mut self, margins: Margins) {
        self.margins = margins;
        self.margins_explicit = true;
        self.update_layout();
    }

    fn margins(&self) -> Margins {
        self.margins
    }

    fn set_default_margin(&mut self, margin: i32) {
        if !self.margins_explicit {
            self.margins = Margins::new(margin, margin, margin, margin);
            self.invalidate();
        }
    }

    fn set_nested(&mut self) {
        self.set_default_margin(0);
        self.margins_explicit = true;
        self.nested = true;
    }

    fn is_nested(&self) -> bool {
        self.nested
    }

    fn set_spacing(&mut self, spacing: i32) {
        self.spacing = spacing;
        self.propagate_smart_spacing();
        self.update_layout();
    }

    fn spacing(&self) -> i32 {
        self.spacing_value()
    }

    fn alignment(&self) -> Alignment {
        self.alignment
    }

    fn set_layout_alignment(&mut self, alignment: Alignment) {
        if self.alignment != alignment {
            self.alignment = alignment;
            self.update_layout();
        }
    }

    fn set_smart_spacing(&mut self, spacing: i32) {
        if self.smart_spacing != spacing {
            self.smart_spacing = spacing;
            self.propagate_smart_spacing();
            self.update_layout();
        }
    }

    fn size_hint(&self) -> Size {
        self.ensure_geom().hint
    }

    fn minimum_size(&self) -> Size {
        self.ensure_geom().min
    }

    fn maximum_size(&self) -> Size {
        let mut max = self.ensure_geom().max;
        if self.alignment.horizontal() {
            max.width = LAYOUT_SIZE_MAX;
        }
        if self.alignment.vertical() {
            max.height = LAYOUT_SIZE_MAX;
        }
        max
    }

    fn expanding_directions(&self) -> (bool, bool) {
        self.ensure_geom().expanding
    }

    fn has_height_for_width(&self) -> bool {
        self.ensure_geom().has_hfw
    }

    fn is_empty(&self) -> bool {
        self.items
            .iter()
            .all(|item| item.spacer.is_some() || entry_is_empty(&item.widget, item.nested))
    }

    fn height_for_width(&self, width: i32) -> i32 {
        let geom = self.ensure_geom();
        if !geom.has_hfw {
            return -1;
        }
        let m = self.margins;
        self.calc_hfw(&geom, width - m.left - m.right) + m.top + m.bottom
    }

    fn invalidate(&mut self) {
        self.metric_dirty.set(true);
        self.needs_activation.set(true);
        *self.geom_cache.borrow_mut() = None;
    }

    fn is_dirty(&self) -> bool {
        self.metric_dirty.get() || self.needs_activation.get()
    }

    fn activate(&mut self) {
        if !self.needs_activation.get() {
            return;
        }
        if items_busy(self.items.iter().map(|i| &i.widget)) {
            crate::layout_scheduler::LayoutScheduler::note_deferred();
            return;
        }
        self.needs_activation.set(false);
        if self.items.is_empty() {
            return;
        }

        let geom = self.ensure_geom().clone();
        let placed = self.placed_rect(&geom);
        let m = self.margins;
        let s = Rect::new(
            placed.x + m.left,
            placed.y + m.top,
            placed.width - m.left - m.right,
            placed.height - m.top - m.bottom,
        );
        let mut chain = geom.chain;
        let horz = self.direction == Direction::LeftToRight;
        let n = self.items.len();

        if !horz && geom.has_hfw {
            for (i, item) in self.items.iter().enumerate() {
                if item.spacer.is_none() {
                    let w = item.widget.borrow();
                    if item_has_height_for_width(&**w) {
                        let min_w = item_minimum_size(&**w).width;
                        let eff_w = s.width.min(geom.limits[i].item_max.width).max(min_w);
                        let h = item_height_for_width(&**w, eff_w);
                        chain[i].size_hint = h;
                        chain[i].minimum_size = h;
                    }
                }
            }
        }

        let (pos, space) = if horz {
            (s.x, s.width)
        } else {
            (s.y, s.height)
        };
        solve_track_distribution(&mut chain, 0, n, pos, space, -1);

        let rtl = GuiApplication::is_right_to_left();
        for (i, item) in self.items.iter().enumerate() {
            let data = &chain[i];
            let rect = if horz {
                let x = if rtl {
                    2 * s.x + s.width - data.pos - data.size
                } else {
                    data.pos
                };
                Rect::new(x, s.y, data.size, s.height)
            } else {
                Rect::new(s.x, data.pos, s.width, data.size)
            };

            if item.spacer.is_some() {
                let old_size = {
                    let w = item.widget.borrow();
                    let g = w.geometry();
                    w.set_geometry(rect);
                    Size::new(g.width, g.height)
                };
                relayout_child_after_resize(&item.widget, old_size);
            } else if item.nested {
                item.widget.borrow().set_geometry(rect);
                set_nested_layout_geometry(&item.widget);
            } else {
                let old_size = {
                    let w = item.widget.borrow();
                    let g = w.geometry();
                    item_set_geometry_with(&**w, rect, item.alignment, geom.limits[i]);
                    Size::new(g.width, g.height)
                };
                relayout_child_after_resize(&item.widget, old_size);
            }
        }
    }

    fn size_constraint(&self) -> SizeConstraint {
        self.size_constraint
    }

    fn set_size_constraint(&mut self, constraint: SizeConstraint) {
        if self.size_constraint != constraint {
            self.size_constraint = constraint;
            self.update_layout();
        }
    }
}

/// Entry placed in a [`GridLayout`] cell or span of cells.
pub struct GridItem {
    pub widget: WidgetRef,
    pub row: usize,
    pub column: usize,
    pub row_span: usize,
    pub col_span: usize,
    pub alignment: Alignment,
    pub nested: bool,
}

#[derive(Clone)]
struct GridGeom {
    rows: Vec<TrackConstraint>,
    cols: Vec<TrackConstraint>,
    limits: Vec<ItemLimits>,
    hint: Size,
    min: Size,
    expanding: (bool, bool),
    max: Size,
    has_hfw: bool,
}

/// Grid layout arranging widgets in a 2D grid of rows and columns.
///
/// ```compile_fail
/// use ferrokit_widgets::{GridLayout, Layout};
/// let mut grid = GridLayout::new();
/// grid.add_stretch(1);
/// ```
pub struct GridLayout {
    geometry: Rect,
    margins: Margins,
    margins_explicit: bool,
    h_spacing: i32,
    v_spacing: i32,
    smart_spacing: i32,
    alignment: Alignment,
    items: Vec<GridItem>,
    row_stretches: Vec<u32>,
    col_stretches: Vec<u32>,
    col_min_widths: Vec<i32>,
    row_min_heights: Vec<i32>,
    metric_dirty: Cell<bool>,
    needs_activation: Cell<bool>,
    size_constraint: SizeConstraint,
    nested: bool,
    geom_cache: RefCell<Option<GridGeom>>,
}

impl GridLayout {
    /// Creates an empty grid layout.
    pub fn new() -> Self {
        Self {
            geometry: Rect::new(0, 0, 0, 0),
            margins: Margins::new(0, 0, 0, 0),
            margins_explicit: false,
            h_spacing: -1,
            v_spacing: -1,
            smart_spacing: -1,
            alignment: Alignment::NONE,
            items: Vec::new(),
            row_stretches: Vec::new(),
            col_stretches: Vec::new(),
            col_min_widths: Vec::new(),
            row_min_heights: Vec::new(),
            metric_dirty: Cell::new(true),
            needs_activation: Cell::new(true),
            size_constraint: SizeConstraint::SetDefaultConstraint,
            nested: false,
            geom_cache: RefCell::new(None),
        }
    }

    /// Adds a widget at `(row, column)` spanning one cell.
    pub fn add_widget(&mut self, widget: WidgetRef, row: usize, column: usize) {
        self.add_widget_aligned(widget, row, column, 1, 1, Alignment::NONE);
    }

    /// Adds a widget spanning `row_span` rows and `col_span` columns.
    pub fn add_widget_with_span(
        &mut self,
        widget: WidgetRef,
        row: usize,
        column: usize,
        row_span: usize,
        col_span: usize,
    ) {
        self.add_widget_aligned(widget, row, column, row_span, col_span, Alignment::NONE);
    }

    /// Returns the stretch factor of `row`.
    pub fn row_stretch(&self, row: usize) -> u32 {
        self.row_stretches.get(row).copied().unwrap_or(0)
    }

    /// Returns the stretch factor of `col`.
    pub fn column_stretch(&self, col: usize) -> u32 {
        self.col_stretches.get(col).copied().unwrap_or(0)
    }

    /// Returns the explicit minimum height configured for `row`.
    pub fn row_minimum_height(&self, row: usize) -> i32 {
        self.row_min_heights.get(row).copied().unwrap_or(0)
    }

    /// Returns the explicit minimum width configured for `col`.
    pub fn column_minimum_width(&self, col: usize) -> i32 {
        self.col_min_widths.get(col).copied().unwrap_or(0)
    }

    /// Returns the effective horizontal spacing between columns.
    pub fn horizontal_spacing(&self) -> i32 {
        if self.h_spacing >= 0 {
            self.h_spacing
        } else {
            self.smart_spacing
        }
    }

    /// Returns the effective vertical spacing between rows.
    pub fn vertical_spacing(&self) -> i32 {
        if self.v_spacing >= 0 {
            self.v_spacing
        } else {
            self.smart_spacing
        }
    }

    fn gap_h(&self) -> i32 {
        self.horizontal_spacing().max(0)
    }

    fn gap_v(&self) -> i32 {
        self.vertical_spacing().max(0)
    }

    fn propagate_smart_spacing(&mut self) {
        let sv = self.spacing();
        for item in &self.items {
            if item.nested
                && let Some(mut child) = item.widget.borrow_mut().layout_ref_mut()
            {
                child.set_smart_spacing(sv);
            }
        }
    }

    /// Adds a widget with explicit span and cell alignment.
    pub fn add_widget_aligned(
        &mut self,
        widget: WidgetRef,
        row: usize,
        column: usize,
        row_span: usize,
        col_span: usize,
        alignment: Alignment,
    ) {
        self.items.push(GridItem {
            widget,
            row,
            column,
            row_span: row_span.max(1),
            col_span: col_span.max(1),
            alignment,
            nested: false,
        });
        self.update_layout();
    }

    /// Wraps `layout` in a nested holder widget, inserts it into the grid, and returns the holder.
    pub fn add_layout(
        &mut self,
        layout: Box<dyn Layout>,
        row: usize,
        column: usize,
        row_span: usize,
        col_span: usize,
        alignment: Alignment,
    ) -> WidgetRef {
        let mut holder = EmptyWidget::with_geometry(Rect::new(0, 0, 0, 0));
        holder.set_layout(layout);
        if let Some(mut child) = holder.layout_ref_mut() {
            child.set_nested();
            child.set_smart_spacing(self.spacing());
            child.set_layout_alignment(alignment);
        }
        let widget: WidgetRef = Rc::new(RefCell::new(Box::new(holder)));
        self.items.push(GridItem {
            widget: Rc::clone(&widget),
            row,
            column,
            row_span: row_span.max(1),
            col_span: col_span.max(1),
            alignment: Alignment::NONE,
            nested: true,
        });
        self.update_layout();
        widget
    }

    /// Removes the first occurrence of `widget` from the grid, returning `true` if removed.
    pub fn remove_widget(&mut self, widget: &WidgetRef) -> bool {
        if let Some(pos) = self
            .items
            .iter()
            .position(|i| Rc::ptr_eq(&i.widget, widget))
        {
            self.items.remove(pos);
            self.update_layout();
            true
        } else {
            false
        }
    }

    /// Sets the stretch factor of `row`.
    pub fn set_row_stretch(&mut self, row: usize, stretch: u32) {
        if row >= self.row_stretches.len() {
            self.row_stretches.resize(row + 1, 0);
        }
        if self.row_stretches[row] != stretch {
            self.row_stretches[row] = stretch;
            self.update_layout();
        }
    }

    /// Sets the stretch factor of `col`.
    pub fn set_column_stretch(&mut self, col: usize, stretch: u32) {
        if col >= self.col_stretches.len() {
            self.col_stretches.resize(col + 1, 0);
        }
        if self.col_stretches[col] != stretch {
            self.col_stretches[col] = stretch;
            self.update_layout();
        }
    }

    /// Sets the minimum width of `col`.
    pub fn set_column_minimum_width(&mut self, col: usize, min_w: i32) {
        if col >= self.col_min_widths.len() {
            self.col_min_widths.resize(col + 1, 0);
        }
        if self.col_min_widths[col] != min_w {
            self.col_min_widths[col] = min_w;
            self.update_layout();
        }
    }

    /// Sets the minimum height of `row`.
    pub fn set_row_minimum_height(&mut self, row: usize, min_h: i32) {
        if row >= self.row_min_heights.len() {
            self.row_min_heights.resize(row + 1, 0);
        }
        if self.row_min_heights[row] != min_h {
            self.row_min_heights[row] = min_h;
            self.update_layout();
        }
    }

    /// Sets the horizontal spacing between columns.
    pub fn set_horizontal_spacing(&mut self, spacing: i32) {
        if self.h_spacing != spacing {
            self.h_spacing = spacing;
            self.propagate_smart_spacing();
            self.update_layout();
        }
    }

    /// Sets the vertical spacing between rows.
    pub fn set_vertical_spacing(&mut self, spacing: i32) {
        if self.v_spacing != spacing {
            self.v_spacing = spacing;
            self.propagate_smart_spacing();
            self.update_layout();
        }
    }

    /// Returns the number of rows in the grid.
    pub fn row_count(&self) -> usize {
        let item_rows = self
            .items
            .iter()
            .map(|i| i.row + i.row_span)
            .max()
            .unwrap_or(0);
        item_rows
            .max(self.row_stretches.len())
            .max(self.row_min_heights.len())
    }

    /// Returns the number of columns in the grid.
    pub fn column_count(&self) -> usize {
        let item_cols = self
            .items
            .iter()
            .map(|i| i.column + i.col_span)
            .max()
            .unwrap_or(0);
        item_cols
            .max(self.col_stretches.len())
            .max(self.col_min_widths.len())
    }

    fn setup_layout_data(
        &self,
    ) -> (
        Vec<TrackConstraint>,
        Vec<TrackConstraint>,
        Vec<ItemLimits>,
        bool,
    ) {
        let rr = self.row_count();
        let cc = self.column_count();

        let mut rows: Vec<TrackConstraint> = (0..rr)
            .map(|r| {
                let stretch = self.row_stretch(r) as i32;
                let min = self.row_minimum_height(r);
                let mut tc = TrackConstraint::default();
                tc.init(stretch, min);
                tc.empty = true;
                tc.maximum_size = if stretch != 0 { LAYOUT_SIZE_MAX } else { min };
                tc
            })
            .collect();

        let mut cols: Vec<TrackConstraint> = (0..cc)
            .map(|c| {
                let stretch = self.column_stretch(c) as i32;
                let min = self.column_minimum_width(c);
                let mut tc = TrackConstraint::default();
                tc.init(stretch, min);
                tc.empty = true;
                tc.maximum_size = if stretch != 0 { LAYOUT_SIZE_MAX } else { min };
                tc
            })
            .collect();

        let mut boxes = Vec::with_capacity(self.items.len());
        let mut has_hfw = false;
        let mut grid: Vec<Option<usize>> = vec![None; rr * cc];
        let mut has_multi = false;

        for (i, item) in self.items.iter().enumerate() {
            let empty = entry_is_empty(&item.widget, item.nested);
            let w = item.widget.borrow();
            let mut il = ItemLimits::of(&**w, item.alignment);
            if item.nested
                && let Some(inner) = w.layout_ref_mut()
            {
                il.item_max = inner.maximum_size();
            }
            if item_has_height_for_width(&**w) {
                has_hfw = true;
            }
            let hint = item_size_hint(&**w);
            let min = item_minimum_size(&**w);
            let max = il.item_max;
            let exp = item_expanding(&**w, item.alignment);
            let pol = w.size_policy();
            drop(w);
            boxes.push(il);

            let to_row = item.row + item.row_span - 1;
            let to_col = item.column + item.col_span - 1;

            if item.row == to_row {
                if !empty {
                    if self.row_stretch(item.row) == 0 {
                        rows[item.row].stretch =
                            rows[item.row].stretch.max(pol.vertical_stretch as i32);
                    }
                    rows[item.row].size_hint = rows[item.row].size_hint.max(hint.height);
                    rows[item.row].minimum_size = rows[item.row].minimum_size.max(min.height);
                    let row = &mut rows[item.row];
                    compute_expanding_limit(
                        &mut row.maximum_size,
                        &mut row.expansive,
                        &mut row.empty,
                        max.height,
                        exp.1,
                        empty,
                    );
                }
            } else {
                has_multi = true;
                init_empty_multi_box(&mut rows, item.row, to_row);
            }

            if item.column == to_col {
                if !empty {
                    if self.column_stretch(item.column) == 0 {
                        cols[item.column].stretch =
                            cols[item.column].stretch.max(pol.horizontal_stretch as i32);
                    }
                    cols[item.column].size_hint = cols[item.column].size_hint.max(hint.width);
                    cols[item.column].minimum_size = cols[item.column].minimum_size.max(min.width);
                    let col = &mut cols[item.column];
                    compute_expanding_limit(
                        &mut col.maximum_size,
                        &mut col.expansive,
                        &mut col.empty,
                        max.width,
                        exp.0,
                        empty,
                    );
                }
            } else {
                has_multi = true;
                init_empty_multi_box(&mut cols, item.column, to_col);
            }

            for r in item.row..=to_row {
                for c in item.column..=to_col {
                    grid[r * cc + c] = Some(i);
                }
            }
        }

        let empty_of = |idx: usize| entry_is_empty(&self.items[idx].widget, self.items[idx].nested);
        setup_spacings(&mut cols, &grid, cc, self.gap_h(), true, &empty_of);
        setup_spacings(&mut rows, &grid, cc, self.gap_v(), false, &empty_of);

        if has_multi {
            for item in &self.items {
                let empty = entry_is_empty(&item.widget, item.nested);
                if empty {
                    continue;
                }
                let w = item.widget.borrow();
                let hint = item_size_hint(&**w);
                let min = item_minimum_size(&**w);
                let pol = w.size_policy();
                drop(w);

                if item.row_span > 1 {
                    let to_row = item.row + item.row_span - 1;
                    distribute_multi_box(
                        &mut rows,
                        item.row,
                        to_row,
                        min.height,
                        hint.height,
                        &self.row_stretches,
                        pol.vertical_stretch as i32,
                    );
                }
                if item.col_span > 1 {
                    let to_col = item.column + item.col_span - 1;
                    distribute_multi_box(
                        &mut cols,
                        item.column,
                        to_col,
                        min.width,
                        hint.width,
                        &self.col_stretches,
                        pol.horizontal_stretch as i32,
                    );
                }
            }
        }

        for row in &mut rows {
            row.expansive = row.expansive || row.stretch > 0;
        }
        for col in &mut cols {
            col.expansive = col.expansive || col.stretch > 0;
        }

        (rows, cols, boxes, has_hfw)
    }

    fn ensure_geom(&self) -> Ref<'_, GridGeom> {
        if self.metric_dirty.get() || self.geom_cache.borrow().is_none() {
            let (rows, cols, limits, has_hfw) = self.setup_layout_data();
            let hint_raw = find_size(&rows, &cols, |t| t.size_hint);
            let min_raw = find_size(&rows, &cols, |t| t.minimum_size);
            let max_raw = find_size(&rows, &cols, |t| t.maximum_size);
            let expanding = (
                cols.iter().any(|c| c.expansive),
                rows.iter().any(|r| r.expansive),
            );
            let m = self.margins;
            let extra_w = m.left + m.right;
            let extra_h = m.top + m.bottom;

            let min = Size::new(min_raw.width + extra_w, min_raw.height + extra_h);
            let hint = Size::new(hint_raw.width + extra_w, hint_raw.height + extra_h);
            let max = Size::new(
                (max_raw.width as i64 + extra_w as i64).min(LAYOUT_SIZE_MAX as i64) as i32,
                (max_raw.height as i64 + extra_h as i64).min(LAYOUT_SIZE_MAX as i64) as i32,
            );

            let geom = GridGeom {
                rows,
                cols,
                limits,
                hint,
                min,
                expanding,
                max,
                has_hfw,
            };
            *self.geom_cache.borrow_mut() = Some(geom);
            self.metric_dirty.set(false);
        }
        Ref::map(self.geom_cache.borrow(), |opt| opt.as_ref().unwrap())
    }

    fn cell_width(cols: &[TrackConstraint], item: &GridItem) -> i32 {
        let last = &cols[item.column + item.col_span - 1];
        last.pos + last.size - cols[item.column].pos
    }

    fn hfw_rows(
        &self,
        base_rows: &[TrackConstraint],
        cols: &[TrackConstraint],
    ) -> Vec<TrackConstraint> {
        let mut rows = base_rows.to_vec();
        for (i, row) in rows.iter_mut().enumerate() {
            let min_h = self.row_min_heights.get(i).copied().unwrap_or(0);
            row.size_hint = min_h;
            row.minimum_size = min_h;
        }

        let mut has_multi_row = false;
        let mut heights = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let empty = entry_is_empty(&item.widget, item.nested);
            let (min_h, hint_h) = if empty {
                (0, 0)
            } else {
                let w = item.widget.borrow();
                if item_has_height_for_width(&**w) {
                    let h = item_height_for_width(&**w, Self::cell_width(cols, item));
                    (h, h)
                } else {
                    (item_minimum_size(&**w).height, item_size_hint(&**w).height)
                }
            };
            heights.push((min_h, hint_h));
            if !empty && item.row_span == 1 {
                rows[item.row].size_hint = rows[item.row].size_hint.max(hint_h);
                rows[item.row].minimum_size = rows[item.row].minimum_size.max(min_h);
            } else if !empty && item.row_span > 1 {
                has_multi_row = true;
            }
        }

        if has_multi_row {
            for (i, item) in self.items.iter().enumerate() {
                if item.row_span > 1 && !entry_is_empty(&item.widget, item.nested) {
                    let to_row = item.row + item.row_span - 1;
                    let (min_h, hint_h) = heights[i];
                    distribute_multi_box(
                        &mut rows,
                        item.row,
                        to_row,
                        min_h,
                        hint_h,
                        &self.row_stretches,
                        0,
                    );
                }
            }
        }

        rows
    }
}

impl Default for GridLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl Layout for GridLayout {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn geometry(&self) -> Rect {
        self.geometry
    }

    fn set_geometry(&mut self, rect: Rect) {
        if self.geometry == rect && !self.needs_activation.get() {
            return;
        }
        self.geometry = rect;
        self.needs_activation.set(true);
        self.activate();
    }

    fn add_widget(&mut self, widget: WidgetRef) {
        let row = self.row_count();
        self.add_widget_aligned(widget, row, 0, 1, 1, Alignment::NONE);
    }

    fn set_alignment(&mut self, widget: &WidgetRef, alignment: Alignment) -> bool {
        for item in &mut self.items {
            if Rc::ptr_eq(&item.widget, widget) {
                if item.nested {
                    if let Some(mut child) = item.widget.borrow_mut().layout_ref_mut() {
                        child.set_layout_alignment(alignment);
                    }
                } else {
                    item.alignment = alignment;
                }
                self.update_layout();
                return true;
            }
        }
        false
    }

    fn widgets(&self) -> Vec<WidgetRef> {
        self.items.iter().map(|i| Rc::clone(&i.widget)).collect()
    }

    fn set_margins(&mut self, margins: Margins) {
        self.margins = margins;
        self.margins_explicit = true;
        self.update_layout();
    }

    fn margins(&self) -> Margins {
        self.margins
    }

    fn set_default_margin(&mut self, margin: i32) {
        if !self.margins_explicit {
            self.margins = Margins::new(margin, margin, margin, margin);
            self.invalidate();
        }
    }

    fn set_nested(&mut self) {
        self.set_default_margin(0);
        self.margins_explicit = true;
        self.nested = true;
    }

    fn is_nested(&self) -> bool {
        self.nested
    }

    fn set_spacing(&mut self, spacing: i32) {
        self.h_spacing = spacing;
        self.v_spacing = spacing;
        self.propagate_smart_spacing();
        self.update_layout();
    }

    fn spacing(&self) -> i32 {
        let h = self.horizontal_spacing();
        let v = self.vertical_spacing();
        if h == v { h } else { -1 }
    }

    fn alignment(&self) -> Alignment {
        self.alignment
    }

    fn set_layout_alignment(&mut self, alignment: Alignment) {
        if self.alignment != alignment {
            self.alignment = alignment;
            self.update_layout();
        }
    }

    fn set_smart_spacing(&mut self, spacing: i32) {
        if self.smart_spacing != spacing {
            self.smart_spacing = spacing;
            self.propagate_smart_spacing();
            self.update_layout();
        }
    }

    fn size_hint(&self) -> Size {
        self.ensure_geom().hint
    }

    fn minimum_size(&self) -> Size {
        self.ensure_geom().min
    }

    fn maximum_size(&self) -> Size {
        let mut max = self.ensure_geom().max;
        if self.alignment.horizontal() {
            max.width = LAYOUT_SIZE_MAX;
        }
        if self.alignment.vertical() {
            max.height = LAYOUT_SIZE_MAX;
        }
        max
    }

    fn expanding_directions(&self) -> (bool, bool) {
        self.ensure_geom().expanding
    }

    fn has_height_for_width(&self) -> bool {
        self.ensure_geom().has_hfw
    }

    fn is_empty(&self) -> bool {
        self.items
            .iter()
            .all(|item| entry_is_empty(&item.widget, item.nested))
    }

    fn height_for_width(&self, width: i32) -> i32 {
        let geom = self.ensure_geom();
        if !geom.has_hfw {
            return -1;
        }
        let m = self.margins;
        let mut cols = geom.cols.clone();
        let nc = cols.len();
        solve_track_distribution(&mut cols, 0, nc, 0, width - m.left - m.right, -1);
        let rows = self.hfw_rows(&geom.rows, &cols);
        let hint = find_size(&rows, &cols, |t| t.size_hint);
        hint.height + m.top + m.bottom
    }

    fn minimum_height_for_width(&self, width: i32) -> i32 {
        let geom = self.ensure_geom();
        if !geom.has_hfw {
            return -1;
        }
        let m = self.margins;
        let mut cols = geom.cols.clone();
        let nc = cols.len();
        solve_track_distribution(&mut cols, 0, nc, 0, width - m.left - m.right, -1);
        let rows = self.hfw_rows(&geom.rows, &cols);
        let min = find_size(&rows, &cols, |t| t.minimum_size);
        min.height + m.top + m.bottom
    }

    fn invalidate(&mut self) {
        self.metric_dirty.set(true);
        self.needs_activation.set(true);
        *self.geom_cache.borrow_mut() = None;
    }

    fn is_dirty(&self) -> bool {
        self.metric_dirty.get() || self.needs_activation.get()
    }

    fn activate(&mut self) {
        if !self.needs_activation.get() {
            return;
        }
        if items_busy(self.items.iter().map(|i| &i.widget)) {
            crate::layout_scheduler::LayoutScheduler::note_deferred();
            return;
        }
        self.needs_activation.set(false);
        if self.items.is_empty() {
            return;
        }

        let geom = self.ensure_geom().clone();
        let m = self.margins;
        let s = Rect::new(
            self.geometry.x + m.left,
            self.geometry.y + m.top,
            self.geometry.width - m.left - m.right,
            self.geometry.height - m.top - m.bottom,
        );

        let mut cols = geom.cols;
        let nc = cols.len();
        solve_track_distribution(&mut cols, 0, nc, s.x, s.width, -1);

        let mut rows = if geom.has_hfw {
            self.hfw_rows(&geom.rows, &cols)
        } else {
            geom.rows
        };
        let nr = rows.len();
        solve_track_distribution(&mut rows, 0, nr, s.y, s.height, -1);

        let rtl = GuiApplication::is_right_to_left();
        for (i, item) in self.items.iter().enumerate() {
            let col_start = &cols[item.column];
            let col_end = &cols[item.column + item.col_span - 1];
            let row_start = &rows[item.row];
            let row_end = &rows[item.row + item.row_span - 1];

            let width = col_end.pos + col_end.size - col_start.pos;
            let height = row_end.pos + row_end.size - row_start.pos;
            let left = if rtl {
                2 * s.x + s.width - col_start.pos - width
            } else {
                col_start.pos
            };
            let rect = Rect::new(left, row_start.pos, width, height);

            if item.nested {
                item.widget.borrow().set_geometry(rect);
                set_nested_layout_geometry(&item.widget);
            } else {
                let old_size = {
                    let w = item.widget.borrow();
                    let g = w.geometry();
                    item_set_geometry_with(&**w, rect, item.alignment, geom.limits[i]);
                    Size::new(g.width, g.height)
                };
                relayout_child_after_resize(&item.widget, old_size);
            }
        }
    }

    fn size_constraint(&self) -> SizeConstraint {
        self.size_constraint
    }

    fn set_size_constraint(&mut self, constraint: SizeConstraint) {
        if self.size_constraint != constraint {
            self.size_constraint = constraint;
            self.update_layout();
        }
    }
}

pub(crate) fn relayout_child_after_resize(child: &WidgetRef, old_size: Size) {
    let w = child.borrow();
    let g = w.geometry();
    let needs = w
        .layout_ref_mut()
        .map(|l| old_size != Size::new(g.width, g.height) || l.is_dirty());
    drop(w);
    if needs == Some(true) {
        crate::layout_scheduler::LayoutScheduler::request_layout(child);
    }
}
