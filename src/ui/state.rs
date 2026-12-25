//! UI state: what is hovered, scrolled, being edited. The paint
//! pass registers clickable regions; the message loop hit-tests
//! against them. Every region is a computed rect.

use crate::core::confirm::Confirm;
use crate::core::layout::{tip_source, Rect, TipSource};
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
    /// Open the update dialog (banner click).
    UpdateOpen,
    /// Update dialog: download and install.
    UpdateInstall,
    /// Update dialog: Later / Close (banner hidden this run).
    UpdateLater,
    /// Update dialog: Dismiss this version for good.
    UpdateDismiss,
    /// Update dialog: cancel the download.
    UpdateCancel,
    /// Banner ✕: dismiss this version for good.
    UpdateBannerDismiss,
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
    /// The list clip the region was pushed under, if any. The
    /// focus ring stays inside it: a half-scrolled row's ring
    /// must not paint over the headings or the status bar.
    pub clip: Option<Rect>,
    /// The exact control the focus ring hugs, when it is
    /// smaller than the clickable rect: a switch inside its
    /// labeled row, the name inside a list row, a banner's
    /// open chevron. The whole rect still clicks and hovers;
    /// only the ring shrinks, so it never runs around a
    /// whole row, card or banner over its text.
    pub ring: Option<Rect>,
}

/// A modal prompt the window draws over everything else.
#[derive(Clone, Debug)]
pub enum Prompt {
    /// Type CONFIRM to run a destructive action.
    Confirm(Confirm),
    /// The update dialog: release notes, progress, and the
    /// Install / Later / Dismiss controls. `scroll` is the
    /// notes offset in pixels.
    Update { scroll: i32 },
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
    /// Region range each overlay layer owned in the last
    /// paint, in paint order: detail, then the schedule
    /// editor over it, then a modal prompt over both. Only
    /// the topmost open layer may hover, Tab, Enter, ring or
    /// tooltip — one shared band let Tab cycle the buried
    /// detail buttons behind the schedule editor and drew
    /// their ring over the prompt. The status bar paints
    /// after every layer and belongs to none of them.
    pub detail_range: Option<(usize, usize)>,
    pub sched_range: Option<(usize, usize)>,
    pub prompt_range: Option<(usize, usize)>,
    /// Keyboard focus: index into regions, Tab moves it,
    /// Enter/Space activates. None until the first Tab. The
    /// act is the identity: regions rebuild every paint and
    /// rows reorder, so the index is re-anchored to the same
    /// control each paint or cleared.
    pub focus: Option<usize>,
    pub focus_act: Option<Act>,
    /// Draw the focus ring only while the keyboard is the
    /// input in use (the UISF_HIDEFOCUS convention): a click
    /// moves focus silently, Tab shows the ring again.
    pub focus_visible: bool,
    /// When keyboard focus last moved, so the focused
    /// control's tooltip rests the same delay as a hovered
    /// one before it shows.
    pub focus_since: std::time::Instant,
    /// Swallow the WM_CHAR that follows a handled Enter/Space/
    /// Tab keydown, or it replays into whatever just opened.
    pub eat_char: bool,
    /// Last painted scrollbar: (track, thumb, grab, total_h,
    /// list_h, scroll slot). The thumb is draggable; clicks
    /// on the track page toward the pointer. The grab strip
    /// is wider than the track but clamped to the gutter:
    /// it used to reach sc(4) into the Usage rows, so a
    /// click on a row's right edge started a drag instead.
    pub scrollbar: Option<(Rect, Rect, Rect, i32, i32, usize)>,
    /// Active thumb drag: (scroll slot, grab offset in thumb,
    /// track, total_h, list_h).
    pub drag_scroll: Option<(usize, i32, Rect, i32, i32)>,
    /// Client-area point the next popup menu opens at: the
    /// click point for the mouse, the focused control for
    /// the keyboard. Consumed by the menu that opens.
    pub menu_at: Option<(i32, i32)>,
    /// Notes scroll range the update dialog measured at the
    /// last paint, so wheel and keys clamp to what is real.
    pub update_max_scroll: i32,
    /// Update notes scrollbar at the last paint: (track,
    /// thumb, grab, total_h, viewport_h). Draggable, with
    /// track clicks, like every other scrollbar.
    pub update_scrollbar: Option<(Rect, Rect, Rect, i32, i32)>,
    /// Active update-notes thumb drag: (grab offset, track,
    /// total_h, viewport_h).
    pub update_drag: Option<(i32, Rect, i32, i32)>,
    /// Parsed release notes, cached by their exact text so a
    /// repaint does not re-parse markdown every frame.
    pub update_notes_cache: Option<(String, Vec<crate::core::update::NoteBlock>)>,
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
            detail_range: None,
            sched_range: None,
            prompt_range: None,
            focus: None,
            focus_act: None,
            focus_visible: false,
            focus_since: std::time::Instant::now(),
            eat_char: false,
            scrollbar: None,
            drag_scroll: None,
            menu_at: None,
            update_max_scroll: 0,
            update_scrollbar: None,
            update_drag: None,
            update_notes_cache: None,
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
            self.focus_visible = false;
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

    /// A click gives the clicked control keyboard focus, the
    /// way a Win32 button takes focus when clicked, but hides
    /// the ring until Tab is used again. Without this, focus
    /// stayed on whatever Tab last touched, so Enter/Space
    /// after clicking elsewhere re-fired that stale control.
    /// Clicking empty space moves nothing, only hides the ring.
    pub fn focus_from_click(&mut self, hit: Option<usize>, act: &Act) {
        self.focus_visible = false;
        if *act != Act::None {
            self.focus = hit;
            self.focus_act = Some(act.clone());
        }
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        // Later regions are painted on top: they win.
        self.regions.iter().rposition(|r| r.rect.contains(x, y))
    }

    /// The region range of the topmost open overlay layer,
    /// or None when no overlay is up (every region answers).
    /// A layer that just opened has no range until the next
    /// paint; it answers with an empty range meanwhile, so
    /// nothing buried can fire in the gap.
    pub fn top_range(&self) -> Option<(usize, usize)> {
        let empty = Some((usize::MAX, usize::MAX));
        if self.prompt.is_some() {
            self.prompt_range.or(empty)
        } else if self.sched_edit.is_some() {
            self.sched_range.or(empty)
        } else if self.detail.is_some() {
            self.detail_range.or(empty)
        } else {
            None
        }
    }

    /// Is region `i` in the topmost open layer (or is no
    /// overlay up, so everything is reachable)?
    pub fn in_top(&self, i: usize) -> bool {
        match self.top_range() {
            Some((from, to)) => i >= from && i < to,
            None => true,
        }
    }

    /// Hit test confined to the topmost open layer: a click
    /// or hover over a buried control answers nothing, even
    /// where the layer above has no region of its own (the
    /// prompt's padding, the space around the schedule
    /// panel over the detail buttons).
    pub fn hit_top(&self, x: i32, y: i32) -> Option<usize> {
        self.regions
            .iter()
            .enumerate()
            .rposition(|(i, r)| self.in_top(i) && r.rect.contains(x, y))
    }

    /// The Tab stops on screen: real actions in the topmost
    /// open layer, one per control. When two regions share
    /// an act (an Apps row and its name), the LAST one is
    /// the stop — the name, not the full-width row whose
    /// ring ran off both window edges.
    pub fn focusable(&self) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        // (filled below; update dialog order applied after)
        for (i, r) in self.regions.iter().enumerate() {
            if !self.in_top(i) || r.act == Act::None || r.rect.w <= 0 || r.rect.h <= 0 {
                continue;
            }
            if let Some(prev) = out.iter().position(|&j| self.regions[j].act == r.act) {
                out.remove(prev);
            }
            out.push(i);
        }
        // Update dialog Tab order is Install, Later, Dismiss
        // (the default button first), whatever the visual
        // left-to-right button order is.
        if matches!(self.prompt, Some(Prompt::Update { .. })) {
            let rank = |act: &Act| match act {
                Act::UpdateInstall => 0,
                Act::UpdateLater => 1,
                Act::UpdateDismiss => 2,
                Act::UpdateCancel => 3,
                _ => 4,
            };
            out.sort_by_key(|&i| rank(&self.regions[i].act));
        }
        out
    }

    /// The region a focused act rings, anchors its menu at
    /// and answers Enter from: the last region carrying it
    /// in the topmost open layer (the name, not the row).
    pub fn region_for_act(&self, act: &Act) -> Option<usize> {
        self.regions
            .iter()
            .enumerate()
            .rposition(|(i, r)| self.in_top(i) && &r.act == act && r.rect.w > 0 && r.rect.h > 0)
    }

    pub fn begin_paint(&mut self) {
        self.regions.clear();
        self.clip = None;
        self.detail_range = None;
        self.sched_range = None;
        self.prompt_range = None;
        // The view repaints its scrollbar if it has one; a
        // stale track from another view must not answer clicks.
        self.scrollbar = None;
        self.update_scrollbar = None;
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
        self.regions.push(Region {
            rect,
            act,
            ctx: None,
            tip: None,
            clip: self.clip,
            ring: None,
        });
    }

    /// Push a clickable rect whose focus ring hugs `ring`
    /// (the exact control inside it) instead of the whole
    /// rect. See the field.
    pub fn push_ring(&mut self, rect: Rect, act: Act, ring: Rect) {
        let rect = self.clipped(rect);
        let ring = self.clipped(ring);
        self.regions.push(Region {
            rect,
            act,
            ctx: None,
            tip: None,
            clip: self.clip,
            ring: Some(ring),
        });
    }

    pub fn push_ctx(&mut self, rect: Rect, act: Act, ctx: Act) {
        let rect = self.clipped(rect);
        self.regions.push(Region {
            rect,
            act,
            ctx: Some(ctx),
            tip: None,
            clip: self.clip,
            ring: None,
        });
    }

    /// Attach a tooltip to the region pushed last.
    pub fn tip(&mut self, text: impl Into<String>) {
        if let Some(r) = self.regions.last_mut() {
            r.tip = Some(text.into());
        }
    }

    /// The tooltip to show now: the hovered region's once the
    /// pointer has rested on it, or the keyboard-focused
    /// region's once focus has rested there — whichever input
    /// moved last (see layout::tip_source). The keyboard tip
    /// anchors at the control itself, since there is no
    /// pointer to follow.
    pub fn active_tip(&self) -> Option<(&str, (i32, i32))> {
        // Only the topmost open layer answers: a tip for a
        // control buried under the schedule editor or the
        // prompt must not show through it.
        let pointer = match (self.hover, self.mouse) {
            (Some(i), Some(_))
                if self.in_top(i) && self.regions.get(i).is_some_and(|r| r.tip.is_some()) =>
            {
                Some(self.hover_since.elapsed().as_millis() as u64)
            }
            _ => None,
        };
        let focused = if self.focus_visible {
            self.focus
                .filter(|&i| self.in_top(i))
                .and_then(|i| self.regions.get(i))
                .filter(|r| Some(&r.act) == self.focus_act.as_ref() && r.tip.is_some())
        } else {
            None
        };
        let keyboard = focused.map(|_| self.focus_since.elapsed().as_millis() as u64);
        match tip_source(pointer, keyboard, TIP_DELAY.as_millis() as u64)? {
            TipSource::Pointer => {
                let (i, m) = (self.hover?, self.mouse?);
                self.regions.get(i)?.tip.as_deref().map(|t| (t, m))
            }
            TipSource::Keyboard => {
                let r = focused?;
                r.tip.as_deref().map(|t| (t, (r.rect.x, r.rect.bottom())))
            }
        }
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

/// Scale a logical size the way every view does.
pub fn sc(v: i32, s: f32) -> i32 {
    (v as f32 * s).round() as i32
}

/// Top of a block of height `block_h` centered in a
/// container of height `container_h`: the block is centered
/// as one piece, so its pieces cannot round apart at
/// 125%/175% the way separate scaled offsets did. Odd slack
/// lands below, never above.
pub fn block_top(container_h: i32, block_h: i32) -> i32 {
    (container_h - block_h) / 2
}

/// A dot of diameter `d` at x `x`, vertically centered in
/// `container` as a bounding rect. Center-plus-radius
/// cannot express an odd diameter: at 125%/175% the old
/// dots sat half a pixel off their container's center.
pub fn centered_dot(container: Rect, x: i32, d: i32) -> Rect {
    Rect::new(x, 0, d, d).center_in(container, d)
}

/// A centered overlay panel of the desired size, shrunk to
/// the body (keeping the margin where the body allows it)
/// and never past the body's edges: the old minimum height
/// let a clamped panel overshoot over the status bar when
/// the work area capped the window below the scaled
/// minimum. Content compresses to the panel it gets.
pub fn panel_rect(
    body: Rect,
    desired_w: i32,
    desired_h: i32,
    margin_w: i32,
    margin_h: i32,
) -> Rect {
    let fit = |desired: i32, span: i32, margin: i32| {
        if span > margin {
            desired.min(span - margin).max(0)
        } else {
            span.max(0)
        }
    };
    let w = fit(desired_w, body.w, margin_w);
    let h = fit(desired_h, body.h, margin_h);
    Rect::new(body.x + (body.w - w) / 2, body.y + (body.h - h) / 2, w, h)
}

/// The keyboard focus ring around the exact control:
/// expanded by a scaled offset on every side, then pulled
/// inside the client area and the region's list clip, so
/// every border is complete and on screen — a tab's top
/// border used to sit above the window, a half-scrolled
/// row's ring painted over the headings, and the offset
/// never scaled. The bound is inset one pixel because the
/// stroke itself reaches a quarter pixel past the rect.
pub fn ring_rect(rect: Rect, clip: Option<Rect>, client: Rect, s: f32) -> Rect {
    let off = sc(2, s);
    let expanded = Rect::new(
        rect.x - off,
        rect.y - off,
        rect.w + off * 2,
        rect.h + off * 2,
    );
    let bound = match clip {
        Some(c) => c.intersect(client),
        None => client,
    };
    let bound = Rect::new(
        bound.x + 1,
        bound.y + 1,
        (bound.w - 2).max(0),
        (bound.h - 2).max(0),
    );
    expanded.intersect(bound)
}

/// The scrollbar's grab strip: wider than the track for an
/// easy grab, but its left edge never crosses into the
/// content — the gutter starts at `list.right() - sc(14)`,
/// which is where the Usage and Diagnostics rows end.
pub fn scrollbar_grab(track: Rect, list: Rect, s: f32) -> Rect {
    let left = (track.x - sc(8, s)).max(list.right() - sc(14, s));
    let right = (track.right() + sc(8, s)).min(list.right());
    Rect::new(left, track.y, (right - left).max(0), track.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    fn region(act: Act, rect: Rect) -> Region {
        Region {
            rect,
            act,
            ctx: None,
            tip: None,
            clip: None,
            ring: None,
        }
    }

    #[test]
    fn tab_stop_and_ring_use_the_name_not_the_row() {
        // An Apps row and its name share Act::AppDetail; the
        // row is full-width, the name is the exact control.
        let mut ui = UiState::new();
        ui.regions = vec![
            region(Act::AppDetail("a.exe".into()), Rect::new(0, 100, 900, 48)),
            region(Act::AppDetail("a.exe".into()), Rect::new(52, 100, 200, 48)),
            region(Act::Block("a.exe".into()), Rect::new(800, 110, 58, 28)),
        ];
        assert_eq!(ui.focusable(), vec![1, 2]);
        assert_eq!(ui.region_for_act(&Act::AppDetail("a.exe".into())), Some(1));
    }

    #[test]
    fn the_ring_hugs_the_exact_control_inside_a_wide_rect() {
        // A labeled switch: the row clicks, the switch rings.
        let mut ui = UiState::new();
        let row = Rect::new(20, 100, 300, 32);
        let switch = Rect::new(284, 106, 36, 20);
        ui.push_ring(row, Act::Focus, switch);
        ui.tip("tip");
        assert_eq!(ui.regions.len(), 1);
        assert_eq!(ui.regions[0].rect, row);
        assert_eq!(ui.regions[0].ring, Some(switch));
        assert_eq!(ui.regions[0].tip.as_deref(), Some("tip"));
        // One Tab stop, and clicks anywhere on the row hit it.
        assert_eq!(ui.focusable(), vec![0]);
        assert_eq!(ui.hit(30, 110), Some(0));
        assert_eq!(ui.hit(300, 110), Some(0));
        // Under a list clip both rects clip together, so a
        // half-scrolled card's ring stays in the list.
        ui.clip = Some(Rect::new(0, 110, 900, 200));
        ui.push_ring(row, Act::Guard, switch);
        assert_eq!(ui.regions[1].rect, Rect::new(20, 110, 300, 22));
        assert_eq!(ui.regions[1].ring, Some(Rect::new(284, 110, 36, 16)));
    }

    #[test]
    fn only_the_topmost_layer_answers() {
        // Detail (0..2), schedule editor over it (2..4),
        // prompt over both (4..6), status after (6).
        let mut ui = UiState::new();
        ui.regions = vec![
            region(Act::Mode("a".into(), Mode::Boost), Rect::new(0, 0, 50, 30)),
            region(Act::ScheduleEdit("a".into()), Rect::new(60, 0, 50, 30)),
            region(Act::SchedDay(1), Rect::new(0, 40, 30, 30)),
            region(Act::ConfirmAccept, Rect::new(40, 40, 50, 30)),
            region(Act::ConfirmAccept, Rect::new(0, 80, 50, 30)),
            region(Act::ConfirmCancel, Rect::new(60, 80, 50, 30)),
            region(Act::Github, Rect::new(0, 120, 20, 20)),
        ];
        ui.detail = Some("a".into());
        ui.detail_range = Some((0, 2));
        ui.sched_edit = Some("a".into());
        ui.sched_range = Some((2, 4));
        // Schedule up: the buried detail buttons are not
        // Tab stops, do not answer Enter's lookup, and a
        // pointer over them hits nothing.
        assert_eq!(ui.focusable(), vec![2, 3]);
        assert_eq!(ui.region_for_act(&Act::Mode("a".into(), Mode::Boost)), None);
        assert_eq!(ui.hit_top(10, 10), None);
        assert_eq!(ui.hit_top(50, 50), Some(3));
        // Prompt over both: only its buttons, and its
        // ConfirmAccept is the prompt's, not the editor's.
        ui.prompt = Some(Prompt::Text {
            title: "t".into(),
            hint: "h".into(),
            value: String::new(),
            act: TextAct::Budget,
            error: None,
        });
        ui.prompt_range = Some((4, 6));
        assert_eq!(ui.focusable(), vec![4, 5]);
        assert_eq!(ui.region_for_act(&Act::ConfirmAccept), Some(4));
        assert_eq!(ui.hit_top(50, 50), None);
        // Prompt closed, editor still up; then detail alone;
        // then nothing: every region answers again.
        ui.prompt = None;
        assert_eq!(ui.focusable(), vec![2, 3]);
        ui.sched_edit = None;
        assert_eq!(ui.focusable(), vec![0, 1]);
        ui.detail = None;
        // No overlay: everything, one stop per act (the two
        // ConfirmAccepts dedupe to the last).
        assert_eq!(ui.focusable(), vec![0, 1, 2, 4, 5, 6]);
        // A layer that just opened, before its first paint,
        // answers with nothing rather than everything.
        ui.sched_edit = Some("a".into());
        ui.sched_range = None;
        assert!(ui.focusable().is_empty());
        assert_eq!(ui.hit_top(50, 50), None);
    }

    #[test]
    fn ring_is_scaled_complete_and_inside_its_bounds() {
        // Exact offsets: sc(2) at 100/125/150/175/200%.
        let offs: Vec<i32> = SCALES.iter().map(|&s| sc(2, s)).collect();
        assert_eq!(offs, vec![2, 3, 3, 4, 4]);
        for s in SCALES {
            let client = Rect::new(0, 0, sc(900, s), sc(600, s));
            // A tab: full header height, top at the window
            // edge. The ring's top border lands inside.
            let tab = Rect::new(sc(100, s), 0, sc(80, s), sc(56, s));
            let ring = ring_rect(tab, None, client, s);
            assert_eq!(ring.y, 1, "scale {s}");
            assert_eq!(ring.x, tab.x - sc(2, s), "scale {s}");
            assert_eq!(ring.right(), tab.right() + sc(2, s), "scale {s}");
            assert_eq!(ring.bottom(), tab.bottom() + sc(2, s), "scale {s}");
            // A half-scrolled row: its region is clipped to
            // the list, and the ring stays in the list too.
            let list = Rect::new(0, sc(136, s), client.w, sc(400, s));
            let row = Rect::new(sc(52, s), list.y, sc(200, s), sc(24, s));
            let ring = ring_rect(row, Some(list), client, s);
            assert_eq!(ring.y, list.y + 1, "scale {s}");
            assert!(ring.bottom() < list.bottom(), "scale {s}");
            // A control at the right edge: right border in.
            let edge = Rect::new(client.w - sc(30, s), sc(10, s), sc(30, s), sc(28, s));
            let ring = ring_rect(edge, None, client, s);
            assert_eq!(ring.right(), client.w - 1, "scale {s}");
            assert!(ring.x >= 1 && ring.y >= 1, "scale {s}");
        }
    }

    #[test]
    fn panels_never_overshoot_the_body() {
        for s in SCALES {
            // Work area caps the window far below the scaled
            // minimum: the panel is the body, not past it.
            for body_h in [0, sc(60, s), sc(120, s), sc(200, s), sc(400, s)] {
                let body = Rect::new(0, sc(108, s), sc(760, s), body_h);
                let panel = panel_rect(body, sc(520, s), sc(300, s), sc(40, s), sc(20, s));
                assert!(panel.y >= body.y, "scale {s} body_h {body_h}");
                assert!(panel.bottom() <= body.bottom(), "scale {s} body_h {body_h}");
                assert!(panel.x >= body.x && panel.right() <= body.right());
            }
            // Room to spare: desired size, dead center, odd
            // slack to the right and below.
            let body = Rect::new(0, 0, sc(761, s), sc(401, s));
            let panel = panel_rect(body, sc(520, s), sc(300, s), sc(40, s), sc(20, s));
            assert_eq!((panel.w, panel.h), (sc(520, s), sc(300, s)));
            assert!((body.w - panel.w) - 2 * panel.x <= 1, "scale {s}");
            assert!((body.h - panel.h) - 2 * panel.y <= 1, "scale {s}");
        }
    }

    #[test]
    fn scrollbar_grab_stays_in_the_gutter() {
        for s in SCALES {
            // Usage: rows end at inner.right(), the scrollbar
            // list extends sc(14) past them into the gutter.
            let rows_right = sc(700, s);
            let list = Rect::new(0, 0, rows_right + sc(14, s), sc(400, s));
            let track = Rect::new(
                list.right() - sc(10, s),
                sc(2, s),
                sc(6, s),
                list.h - sc(4, s),
            );
            let grab = scrollbar_grab(track, list, s);
            assert_eq!(grab.x, rows_right, "scale {s}");
            assert_eq!(grab.right(), list.right(), "scale {s}");
            // Apps: full-width list, buttons end sc(20) from
            // the edge; the grab never reaches them either.
            let list = Rect::new(0, 0, sc(900, s), sc(400, s));
            let track = Rect::new(
                list.right() - sc(10, s),
                sc(2, s),
                sc(6, s),
                list.h - sc(4, s),
            );
            let grab = scrollbar_grab(track, list, s);
            assert!(grab.x >= list.right() - sc(14, s), "scale {s}");
            assert!(grab.x > list.right() - sc(20, s), "scale {s}");
        }
    }

    #[test]
    fn centered_dots_and_blocks_share_the_exact_center() {
        for s in SCALES {
            // Status dot: container sc(30), dot sc(6).
            let r = Rect::new(0, 0, sc(900, s), sc(30, s));
            let d = centered_dot(r, sc(20, s), sc(6, s));
            assert!((2 * d.y + d.h - r.h).abs() <= 1, "scale {s}");
            // Banner dot in the two-line banner: inner height
            // sc(64) - sc(12), dot sc(6).
            let inner = Rect::new(0, 0, sc(800, s), sc(64, s) - sc(12, s));
            let d = centered_dot(inner, sc(11, s), sc(6, s));
            assert!((2 * d.y + d.h - inner.h).abs() <= 1, "scale {s}");
            // A block centered as one piece: margins differ
            // by at most the odd pixel, below.
            let top = block_top(sc(64, s), sc(44, s));
            let below = sc(64, s) - top - sc(44, s);
            assert!(below >= top && below - top <= 1, "scale {s}");
        }
    }
}
