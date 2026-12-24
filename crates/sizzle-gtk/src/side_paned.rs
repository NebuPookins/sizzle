//! A horizontal `Paned` with one side panel whose width follows the user's
//! preference on every allocation, so that a narrow window never becomes the
//! new normal. `GtkPaned` can't be subclassed, so this wraps one.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::gdk::EventType;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{EventControllerLegacy, Orientation, Paned, PropagationPhase, Stack, Widget};
use sizzle_core::{MetadataStore, PanelWidth, PanelWidths};

use crate::panel_layout::{
    git_drag_limit, git_width, preference_after_move, projects_width, projects_yield,
    GitReservation,
};
use crate::timer::TimerSlot;

const SAVE_DELAY: Duration = Duration::from_millis(500);

/// The preferred panel widths, shared by every `SidePaned` and saved shortly
/// after they change.
pub(crate) struct PanelPrefs {
    store: Arc<MetadataStore>,
    widths: Cell<PanelWidths>,
    unsaved: Cell<bool>,
    save_timer: TimerSlot,
}

impl PanelPrefs {
    pub(crate) fn load(store: Arc<MetadataStore>) -> Rc<Self> {
        let widths = store.get_panel_widths();
        log::info!("[panels] loaded preferred widths {widths:?}");
        Rc::new(Self {
            store,
            widths: Cell::new(widths),
            unsaved: Cell::new(false),
            save_timer: TimerSlot::default(),
        })
    }

    fn widths(&self) -> PanelWidths {
        self.widths.get()
    }

    fn set(self: &Rc<Self>, widths: PanelWidths) {
        if widths == self.widths.get() {
            return;
        }
        self.widths.set(widths);
        self.unsaved.set(true);
        let prefs = Rc::clone(self);
        self.save_timer.schedule(SAVE_DELAY, move || prefs.flush());
    }

    /// Save any change still waiting for the timer.
    pub(crate) fn flush(&self) {
        self.save_timer.cancel();
        if !self.unsaved.get() {
            return;
        }
        let widths = self.widths.get();
        match self.store.set_panel_widths(widths) {
            Ok(()) => {
                log::info!("[panels] saved preferred widths {widths:?}");
                self.unsaved.set(false);
            }
            Err(error) => log::error!("[panels] failed to save widths {widths:?}: {error}"),
        }
    }
}

/// Which panel a `SidePaned` sizes.
#[derive(Debug)]
enum Role {
    /// The project list, left of the stack of pages.
    Projects { pages: Stack },
    /// The git panel, right of a project's content.
    Git,
}

/// Everything a `SidePaned` is built from, set once by its constructor.
struct Parts {
    paned: Paned,
    role: Role,
    prefs: Rc<PanelPrefs>,
}

impl Role {
    fn preference(&self, widths: PanelWidths) -> i32 {
        match self {
            Role::Projects { .. } => widths.projects.get(),
            Role::Git => widths.git.get(),
        }
    }

    fn with_preference(&self, widths: PanelWidths, pixels: i32) -> PanelWidths {
        let width = PanelWidth::new(pixels);
        match self {
            Role::Projects { .. } => PanelWidths {
                projects: width,
                ..widths
            },
            Role::Git => PanelWidths {
                git: width,
                ..widths
            },
        }
    }
}

/// The outcome of the last allocation, needed to interpret divider moves.
#[derive(Clone, Copy)]
struct Allocated {
    width: i32,
    handle: i32,
    /// Widest the user can currently make the side panel.
    limit: i32,
}

mod imp {
    use super::*;
    use std::cell::OnceCell;

    #[derive(Default)]
    pub struct SidePaned {
        pub(super) parts: OnceCell<Parts>,
        pub(super) allocated: Cell<Option<Allocated>>,
        /// For the project list: what it would give up to a wider git panel.
        pub(super) yieldable: Cell<i32>,
        /// The preference as it was before the divider move in progress. A
        /// move starts with the first position change after a pointer press or
        /// a change of focus (which is how keyboard moves start and end).
        pub(super) before_move: Cell<Option<i32>>,
        /// Set while we lay out, to tell our position changes from the user's.
        pub(super) allocating: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SidePaned {
        const NAME: &'static str = "SizzleSidePaned";
        type Type = super::SidePaned;
        type ParentType = Widget;
    }

    impl ObjectImpl for SidePaned {
        fn dispose(&self) {
            if let Some(parts) = self.parts.get() {
                parts.paned.unparent();
            }
        }
    }

    impl WidgetImpl for SidePaned {
        fn measure(&self, orientation: Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let Some(Parts { paned, role, .. }) = self.parts.get() else {
                return (0, 0, -1, -1);
            };
            let (min, natural, min_baseline, natural_baseline) =
                paned.measure(orientation, for_size);
            // The git paned lets its divider go anywhere (see `git`), so the
            // room its content needs has to be claimed here.
            let floor = match (role, orientation) {
                (Role::Git, Orientation::Horizontal) => content_min(paned) + handle_width(paned),
                _ => 0,
            };
            (
                min.max(floor),
                natural.max(floor),
                min_baseline,
                natural_baseline,
            )
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            let Some(Parts { paned, role, prefs }) = self.parts.get() else {
                log::error!("[panels] allocated before construction finished");
                return;
            };
            let handle = handle_width(paned);
            let widths = prefs.widths();
            let (side, limit, yieldable) = match role {
                Role::Projects { pages } => {
                    let rest_min = min_width(pages);
                    let git = pages
                        .visible_child()
                        .and_downcast::<super::SidePaned>()
                        .and_then(|page| page.git_reservation(widths.git.get()));
                    let preferred = widths.projects.get();
                    let fit = |preferred| projects_width(preferred, width, handle, rest_min, git);
                    let side = fit(preferred);
                    let yieldable = git.map_or(0, |git| {
                        projects_yield(side, preferred, width, handle, rest_min, git)
                    });
                    (side, fit(width), yieldable)
                }
                Role::Git => {
                    let content_min = content_min(paned);
                    let side = git_width(widths.git.get(), width, handle, content_min);
                    let yieldable = self.obj().projects_yieldable();
                    let limit = git_drag_limit(width, handle, content_min, yieldable);
                    (side, limit, 0)
                }
            };
            let position = convert_side_position(role, side, width, handle).max(0);

            // Set first: the visible page reads it while it is allocated below.
            self.yieldable.set(yieldable);
            self.allocating.set(true);
            paned.set_position(position);
            paned.allocate(width, height, baseline, None);
            self.allocating.set(false);

            // GTK may have clamped the position, so log what it used.
            let side = convert_side_position(role, paned.position(), width, handle);
            log::debug!(
                "[panels] {role:?} width {width}, handle {handle}: side panel {side} (limit {limit})"
            );
            self.allocated.set(Some(Allocated {
                width,
                handle,
                limit,
            }));
        }
    }
}

glib::wrapper! {
    pub struct SidePaned(ObjectSubclass<imp::SidePaned>)
        @extends Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl SidePaned {
    /// The project list beside the stack of pages.
    pub(crate) fn projects(list: &impl IsA<Widget>, pages: &Stack, prefs: &Rc<PanelPrefs>) -> Self {
        let paned = new_paned(list, pages);
        paned.set_shrink_start_child(true);
        paned.set_shrink_end_child(false);
        let role = Role::Projects {
            pages: pages.clone(),
        };
        let this = Self::new(paned, role, prefs);
        // Switching pages doesn't reallocate by itself, but the new page may
        // have a git panel to make room for, or a width changed while hidden.
        let weak = this.downgrade();
        pages.connect_visible_child_notify(move |pages| {
            if let Some(this) = weak.upgrade() {
                this.queue_allocate();
            }
            if let Some(page) = pages.visible_child() {
                page.queue_allocate();
            }
        });
        this
    }

    /// A project's content beside its git panel.
    pub(crate) fn git(
        content: &impl IsA<Widget>,
        git_panel: &impl IsA<Widget>,
        prefs: &Rc<PanelPrefs>,
    ) -> Self {
        let paned = new_paned(content, git_panel);
        // A drag must be able to ask for more than the page currently has room
        // for, since the project list may make way. Layout never does that.
        paned.set_shrink_start_child(true);
        // Allows going under the panel's minimum, and keeps it out of the
        // window's minimum width.
        paned.set_shrink_end_child(true);
        Self::new(paned, Role::Git, prefs)
    }

    fn new(paned: Paned, role: Role, prefs: &Rc<PanelPrefs>) -> Self {
        let this: Self = glib::Object::new();
        paned.set_parent(&this);
        let weak = this.downgrade();
        paned.connect_position_notify(move |paned| {
            if let Some(this) = weak.upgrade() {
                this.divider_moved(paned.position());
            }
        });
        this.track_moves(&paned);
        let parts = Parts {
            paned,
            role,
            prefs: Rc::clone(prefs),
        };
        let fresh = this.imp().parts.set(parts).is_ok();
        debug_assert!(fresh, "a new SidePaned is initialised once");
        this
    }

    /// Notice where one divider move ends and the next begins.
    fn track_moves(&self, paned: &Paned) {
        let pointer = EventControllerLegacy::new();
        pointer.set_propagation_phase(PropagationPhase::Capture);
        let weak = self.downgrade();
        pointer.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                EventType::ButtonPress | EventType::TouchBegin
            ) {
                if let Some(this) = weak.upgrade() {
                    this.imp().before_move.set(None);
                }
            }
            glib::Propagation::Proceed
        });
        paned.add_controller(pointer);

        // Keyboard moves happen while the paned itself has the focus.
        let weak = self.downgrade();
        paned.connect_notify_local(Some("is-focus"), move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.imp().before_move.set(None);
            }
        });

        // Escape returns the divider to a position, which no longer means the
        // same width if the page was resized meanwhile. Restore the preference
        // itself, once GtkPaned is done.
        let weak = self.downgrade();
        paned.connect_local("cancel-position", false, move |_| {
            if let Some(this) = weak.upgrade() {
                let moving = this.imp().parts.get().is_some_and(|p| p.paned.is_focus());
                if let Some(before) = this.imp().before_move.get().filter(|_| moving) {
                    glib::idle_add_local_once(move || this.prefer(before));
                }
            }
            // GtkPaned's own handler runs last and provides the result.
            Some(false.to_value())
        });
    }

    /// Record a divider move made by the user (by mouse or keyboard).
    fn divider_moved(&self, position: i32) {
        let imp = self.imp();
        if imp.allocating.get() {
            return;
        }
        let (Some(Parts { role, prefs, .. }), Some(last)) = (imp.parts.get(), imp.allocated.get())
        else {
            return;
        };
        let side = convert_side_position(role, position, last.width, last.handle);
        let before = imp
            .before_move
            .get()
            .unwrap_or_else(|| role.preference(prefs.widths()));
        imp.before_move.set(Some(before));
        self.prefer(preference_after_move(before, side, last.limit));
    }

    /// Set this panel's preferred width and lay out again, which also puts the
    /// divider back if it was pushed somewhere it can't be.
    fn prefer(&self, pixels: i32) {
        let Some(Parts { role, prefs, .. }) = self.imp().parts.get() else {
            return;
        };
        prefs.set(role.with_preference(prefs.widths(), pixels));
        self.queue_allocate();
        // The project list makes room according to the git preference.
        if let Some(projects) = self.outer() {
            projects.queue_allocate();
        }
    }

    /// The `SidePaned` around this one.
    fn outer(&self) -> Option<SidePaned> {
        self.parent()
            .and_then(|parent| parent.ancestor(SidePaned::static_type()))
            .and_downcast()
    }

    /// What the project list around this page would give up to the git panel.
    fn projects_yieldable(&self) -> i32 {
        self.outer().map_or(0, |outer| outer.imp().yieldable.get())
    }

    /// What a project page needs the project list to leave free.
    fn git_reservation(&self, preferred: i32) -> Option<GitReservation> {
        self.imp()
            .parts
            .get()
            .map(|Parts { paned, .. }| GitReservation {
                preferred,
                content_min: content_min(paned),
                handle: handle_width(paned),
            })
    }
}

fn new_paned(start: &impl IsA<Widget>, end: &impl IsA<Widget>) -> Paned {
    let paned = Paned::new(Orientation::Horizontal);
    paned.set_start_child(Some(start));
    paned.set_end_child(Some(end));
    // With these, GTK uses a set position as-is when the size changes.
    paned.set_resize_start_child(false);
    paned.set_resize_end_child(true);
    paned
}

/// Converts a divider position to the side panel's width, or the reverse: the
/// formula is its own inverse.
fn convert_side_position(role: &Role, value: i32, width: i32, handle: i32) -> i32 {
    match role {
        Role::Projects { .. } => value,
        Role::Git => width - handle - value,
    }
}

fn min_width(widget: &impl IsA<Widget>) -> i32 {
    widget.measure(Orientation::Horizontal, -1).0
}

/// Minimum width of the content next to the git panel.
fn content_min(paned: &Paned) -> i32 {
    paned.start_child().map_or(0, |child| min_width(&child))
}

/// The divider isn't exposed by `GtkPaned`, so find it among its children.
fn handle_width(paned: &Paned) -> i32 {
    let handle = std::iter::successors(paned.first_child(), Widget::next_sibling)
        .find(|child| child.css_name() == "separator");
    match handle {
        Some(handle) => min_width(&handle),
        None => {
            log::error!("[panels] GtkPaned has no separator child; assuming zero width");
            0
        }
    }
}
