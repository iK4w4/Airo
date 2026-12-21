//! UI state: what is hovered, scrolled, being edited. The paint
//! pass registers clickable regions; the message loop hit-tests
//! against them. Every region is a computed rect.

use crate::core::confirm::Confirm;
use crate::core::layout::Rect;
use crate::core::settings::{Mode, SortKey};
use crate::model::TweakId;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Apps,
    Conns,
    Latency,
    Boost,
    Usage,
    Diag,
}

/// How long the pointer rests before a tooltip shows.
pub const TIP_DELAY: std::time::Duration = std::time::Duration::from_millis(600);

pub const TABS: [(Tab, &str); 6] = [
    (Tab::Apps, "Apps"),
    (Tab::Conns, "Connections"),
    (Tab::Latency, "Latency"),
    (Tab::Boost, "Game Boost"),
    (Tab::Usage, "Usage"),
    (Tab::Diag, "Diagnostics"),
];

/// Everything a click can do.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Tab(Tab),
    Mode(String, Mode),
    Block(String),
    AppMenu(String),
    ConnMenu(usize),
    Focus,
    Guard,
    RateEdit,
    RatePresets,
    SearchFocus,
    SearchClear,
    Sort(SortKey),
    ConnFilter(String),
    ConnFilterClear,
    Tweak(TweakId),
    Telegram,
    Github,
    AppMenuMain,
    /// Open the app detail panel for this path.
    AppDetail(String),
    /// Close the app detail panel.
    AppDetailClose,
    /// Open the profile menu.
    ProfileMenu,
    /// Save the current rules as a profile (opens the name prompt).
    ProfileSave,
    /// Delete a saved profile (type-to-confirm).
    ProfileDelete(String),
    /// Edit the schedule for this app.
    ScheduleEdit(String),
    /// Schedule editor: choose the rule mode.
    SchedMode(Mode),
    /// Schedule editor: toggle a weekday bit.
    SchedDay(u8),
    /// Schedule editor: edit the start or end time.
    SchedTime(bool),
    /// Remove the schedule for this app.
    ScheduleClear(String),
    /// Edit the monthly budget.
    BudgetEdit,
    /// Edit one app's own Limit rate (path).
    AppLimitEdit(String),
    /// Export the usage history to CSV.
    ExportUsage,
    /// Copy the diagnostics report.
    DiagCopy,
    /// Save the diagnostics report beside the exe.
    DiagSave,
    /// Dismiss the one-line notice.
    NoticeDismiss,
    /// Confirm-dialog buttons.
    ConfirmAccept,
    ConfirmCancel,
    None,
}

#[derive(Clone, Debug)]
pub struct Region {
    pub rect: Rect,
    pub act: Act,
    /// Right-click target: what the context menu acts on.
    pub ctx: Option<Act>,
    /// Shown after the pointer rests on the region.
    pub tip: Option<String>,
}

/// A modal prompt the window draws over everything else.
#[derive(Clone, Debug)]
pub enum Prompt {
    /// Type CONFIRM to run a destructive action.
    Confirm(Confirm),
    /// A one-line text field (profile name, budget).
    Text {
        title: String,
        hint: String,
        value: String,
        act: TextAct,
        /// Why the last Save did nothing, shown in red under the
        /// field instead of failing silently.
        error: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum TextAct {
    SaveProfile,
    Budget,
    ScheduleStart,
    ScheduleEnd,
    /// One app's own Limit rate (path).
    AppLimit(String),
}

pub struct UiState {
    pub tab: Tab,
    pub scroll: [i32; 6],
    pub hover: Option<usize>,
    pub regions: Vec<Region>,
    /// Search text per view (Apps and Connections keep their own).
    pub search: [String; 6],
    pub search_focus: bool,
    pub rate_edit: Option<String>,
    pub conn_filter: Option<String>,
    /// Last mouse position in the client area, None once it left.
    pub mouse: Option<(i32, i32)>,
    /// The Apps rows' order while the pointer is over the list:
    /// rows hold still under the cursor so a click never lands
    /// on an app that just moved into that spot.
    pub frozen: Option<Vec<String>>,
    /// The Apps list rect from the last paint.
    pub list_rect: Rect,
    /// Effective scale: system DPI scale times the user zoom.
    pub scale: f32,
    /// System DPI scale (1.0 at 96 DPI).
    pub dpi: f32,
    /// User zoom factor from Ctrl+wheel / Ctrl+plus / Ctrl+minus.
    pub zoom: f32,
    pub sort: SortKey,
    pub sort_desc: bool,
    /// Rows shown on the Connections view at the last paint, so a
    /// row's menu acts on what the user saw.
    pub conn_rows: Vec<(String, String, Option<String>, u16)>,
    /// When the hovered region last changed (tooltip delay).
    pub hover_since: std::time::Instant,
    /// Hit-region clip while a scrolled list is drawn; see
    /// `clipped()`. Set by the list views, cleared each paint.
    pub clip: Option<Rect>,
    /// The app whose detail panel is open, if any.
    pub detail: Option<String>,
    /// A modal prompt, drawn over the window.
    pub prompt: Option<Prompt>,
    /// The schedule editor's target path, when it is open.
    pub sched_edit: Option<String>,
    /// The schedule editor's draft.
    pub sched_draft: Option<crate::core::settings::Schedule>,
    /// First region index belonging to an overlay (detail,
    /// schedule editor, prompt) in the last paint. While an
    /// overlay is up, only regions from here may hover.
    pub overlay_from: usize,
    /// End of the overlay's regions (status bar paints after
    /// and is not part of the overlay).
    pub overlay_to: usize,
    /// Keyboard focus: index into regions, Tab moves it,
    /// Enter/Space activates. None until the first Tab. The
    /// act is the identity: regions rebuild every paint and
    /// rows reorder, so the index is re-anchored to the same
    /// control each paint or cleared.
    pub focus: Option<usize>,
    pub focus_act: Option<Act>,
    /// Swallow the WM_CHAR that follows a handled Enter/Space/
    /// Tab keydown, or it replays into whatever just opened.
    pub eat_char: bool,
    /// Last painted scrollbar: (track, thumb, total_h, list_h,
    /// scroll slot). The thumb is draggable; clicks on the
    /// track page toward the pointer.
    pub scrollbar: Option<(Rect, Rect, i32, i32, usize)>,
    /// Active thumb drag: (scroll slot, grab offset in thumb,
    /// track, total_h, list_h).
    pub drag_scroll: Option<(usize, i32, Rect, i32, i32)>,
}

impl UiState {
    pub fn new() -> Self {
        Self {
            tab: Tab::Apps,
            scroll: [0; 6],
            hover: None,
            regions: Vec::new(),
            search: Default::default(),
            search_focus: false,
            rate_edit: None,
            conn_filter: None,
            mouse: None,
            frozen: None,
            list_rect: Rect::default(),
            scale: 1.0,
            dpi: 1.0,
            zoom: 1.0,
            sort: SortKey::Total,
            sort_desc: true,
            conn_rows: Vec::new(),
            hover_since: std::time::Instant::now(),
            clip: None,
            detail: None,
            prompt: None,
            sched_edit: None,
            sched_draft: None,
            overlay_from: usize::MAX,
            overlay_to: usize::MAX,
            focus: None,
            focus_act: None,
            eat_char: false,
            scrollbar: None,
            drag_scroll: None,
        }
    }

    /// Recompute the effective scale after DPI or zoom changes.
    pub fn rescale(&mut self) {
        self.scale = self.dpi * self.zoom;
    }

    pub fn tab_index(&self) -> usize {
        match self.tab {
            Tab::Apps => 0,
            Tab::Conns => 1,
            Tab::Latency => 2,
            Tab::Boost => 3,
            Tab::Usage => 4,
            Tab::Diag => 5,
        }
    }

    pub fn search(&self) -> &str {
        &self.search[self.tab_index()]
    }

    pub fn search_mut(&mut self) -> &mut String {
        let i = self.tab_index();
        &mut self.search[i]
    }

    pub fn has_search(&self) -> bool {
        matches!(self.tab, Tab::Apps | Tab::Conns | Tab::Usage)
    }

    pub fn set_tab(&mut self, t: Tab) {
        if self.tab != t {
            self.tab = t;
            self.hover = None;
            self.focus = None;
            self.focus_act = None;
            self.search_focus = false;
            // A rate edit belongs to the Apps view. Leaving it
            // open across a switch hid it: nav keys died and
            // typed digits went into an invisible buffer that
            // Enter could still commit.
            self.rate_edit = None;
            self.sched_edit = None;
            self.sched_draft = None;
            // The detail panel belongs to the Apps list it came
            // from; left open it floats over the next view and
            // swallows its clicks.
            self.detail = None;
        }
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        // Later regions are painted on top: they win.
        self.regions.iter().rposition(|r| r.rect.contains(x, y))
    }

    pub fn begin_paint(&mut self) {
        self.regions.clear();
        self.clip = None;
        // The view repaints its scrollbar if it has one; a
        // stale track from another view must not answer clicks.
        self.scrollbar = None;
    }

    /// While a scrolled list is being drawn, every region is
    /// intersected with the clip box (see the field) — the same
    /// box painting is clipped to. A half-scrolled row paints
    /// clipped; without this its region still answered clicks
    /// in the band above the list (over the headings, or the
    /// Game Boost intro). Regions are always pushed (possibly
    /// empty) so hover indices stay aligned.
    fn clipped(&self, rect: Rect) -> Rect {
        match self.clip {
            Some(c) => rect.intersect(c),
            None => rect,
        }
    }

    pub fn push(&mut self, rect: Rect, act: Act) {
        let rect = self.clipped(rect);
        self.regions.push(Region { rect, act, ctx: None, tip: None });
    }

    pub fn push_ctx(&mut self, rect: Rect, act: Act, ctx: Act) {
        let rect = self.clipped(rect);
        self.regions.push(Region { rect, act, ctx: Some(ctx), tip: None });
    }

    /// Attach a tooltip to the region pushed last.
    pub fn tip(&mut self, text: impl Into<String>) {
        if let Some(r) = self.regions.last_mut() {
            r.tip = Some(text.into());
        }
    }

    /// The tooltip to show now, if the pointer has rested long
    /// enough on a region that has one.
    pub fn active_tip(&self) -> Option<(&str, (i32, i32))> {
        let i = self.hover?;
        let m = self.mouse?;
        if self.hover_since.elapsed() < TIP_DELAY {
            return None;
        }
        self.regions.get(i)?.tip.as_deref().map(|t| (t, m))
    }

    pub fn set_hover(&mut self, h: Option<usize>) -> bool {
        if h != self.hover {
            self.hover = h;
            self.hover_since = std::time::Instant::now();
            true
        } else {
            false
        }
    }

    /// The index the next pushed region will get; read it before
    /// drawing a control so hover state can style it.
    pub fn next(&self) -> usize {
        self.regions.len()
    }

    pub fn hovered(&self, i: usize) -> bool {
        self.hover == Some(i)
    }

    pub fn mouse_in(&self, r: Rect) -> bool {
        self.mouse.map(|(x, y)| r.contains(x, y)).unwrap_or(false)
    }

    /// Is a modal prompt up? While it is, the window's own
    /// controls do not take clicks or keys.
    pub fn modal(&self) -> bool {
        self.prompt.is_some()
    }
}
