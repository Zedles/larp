//! The settings menu over the game: toggled with F10, driven by a pad's
//! d-pad or left stick, A and B and the shoulders, or by the keyboard's
//! arrows, Enter, Escape, Tab and the page keys (`crate::modules::gameinput`
//! gives the buttons held at each of its polls). While it is open, and
//! until everything is let go after it closes, the title is given no pad
//! or keyboard input. Drawn by `larp_gpu::overlay`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_game::settings::{Page, Target, When};
use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

use crate::modules::gameinput::mouse;

use super::{Pick, QUEUED, State, file, save, share, state};

/// The menu's actions, as bits of what is held.
pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const CONFIRM: u32 = 0x10;
pub const BACK: u32 = 0x20;
pub const PREV_PAGE: u32 = 0x40;
pub const NEXT_PAGE: u32 = 0x80;
pub const TOGGLE: u32 = 0x100;
/// Not the menu's: F7 switches the `first_person` option, menu open or not.
pub const FIRST_PERSON: u32 = 0x200;
/// The row picked back to its default (X on a pad, Space).
pub const RESET: u32 = 0x400;
/// Every option of the tab back to its default, asked first (Y on a pad, F).
pub const RESET_ALL: u32 = 0x800;

/// Queued mouse actions from `WndProc` while the F10 menu is open, drained on
/// the input poll thread under `settings::state()` so `WndProc` never blocks on
/// menu locks or GDI repaints. Hover-driven repaints are intentionally avoided
/// because full-screen GDI repaint of the new look takes ~55-140 ms on 1080p/1440p.
#[derive(Clone, Copy, Debug)]
enum MouseEvent {
    LeftClick(f32, f32),
    RightClick,
    Wheel(i16),
}

static MOUSE_EVENTS: Mutex<Vec<MouseEvent>> = Mutex::new(Vec::new());

/// Queues a left click at normalized window coordinates `[0..=1]` while F10 is open.
pub fn on_mouse_click(nx: f32, ny: f32) {
    if nx.is_finite() && ny.is_finite() {
        let mut q = MOUSE_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() < 32 {
            q.push(MouseEvent::LeftClick(nx, ny));
        }
    }
}

/// Queues a right click (`BACK`) while F10 is open.
pub fn on_mouse_right_click() {
    let mut q = MOUSE_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() < 32 {
        q.push(MouseEvent::RightClick);
    }
}

/// Queues a mouse wheel delta (`WHEEL_DELTA = 120` per notch) while F10 is open.
pub fn on_mouse_wheel(delta: i16) {
    if delta != 0 {
        let mut q = MOUSE_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() < 32 {
            q.push(MouseEvent::Wheel(delta));
        }
    }
}

fn clear_mouse_queue() {
    MOUSE_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Whether the last press came from a pad (the new look shows its buttons).
pub fn from_pad(pad: bool) {
    if let Some(s) = state().as_mut() {
        s.menu.look.pad = pad;
    }
}

const DIRECTIONS: u32 = UP | DOWN | LEFT | RIGHT;
/// A direction held repeats after this, then this often.
const REPEAT_AFTER: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(90);
/// Upper bound on post-close / post-rebind input swallowing: long enough for
/// a slow controller close chord (e.g. holding View+Menu for ~1 s so View does
/// not leak into the title and open the map), yet short enough that a genuinely
/// stuck key or button cannot permanently lock out input devices (#1254).
pub(crate) const SWALLOW_MAX: Duration = Duration::from_secs(2);

/// Tracks every digital input held when closing the F10 menu (or finishing a
/// key rebind) so held keys/buttons are swallowed until released or
/// [`SWALLOW_MAX`] elapses. Analog stick/trigger drift or unrelated inputs
/// pressed after close cannot hold input blocked (#1254).
#[derive(Clone, Debug)]
pub(crate) struct Swallow {
    actions: u32,
    pad_buttons: u32,
    vks: Vec<u8>,
    deadline: Instant,
}

impl Swallow {
    pub(crate) fn start(actions: u32, pad_buttons: u32, raw_vks: &[u8], now: Instant) -> Self {
        Self {
            actions,
            pad_buttons,
            vks: raw_vks.to_vec(),
            deadline: now + SWALLOW_MAX,
        }
    }

    fn any_held(&self, held: u32, pad_buttons: u32, raw_vks: &[u8]) -> bool {
        // Directions also come from the analog stick. Physical D-pad buttons
        // and arrow keys are already tracked by their own bits and key codes.
        (held & self.actions & !DIRECTIONS) != 0
            || (pad_buttons & self.pad_buttons) != 0
            || self.vks.iter().any(|vk| raw_vks.contains(vk))
    }

    pub(crate) fn active(&self, held: u32, pad_buttons: u32, raw_vks: &[u8], now: Instant) -> bool {
        if now >= self.deadline {
            return false;
        }
        self.any_held(held, pad_buttons, raw_vks)
    }
}

const COLUMNS: u16 = 76;
/// Options shown at once; the list scrolls past them.
const VISIBLE: usize = 14;
const LABEL_AT: u16 = 2;
const VALUE_AT: u16 = 34;
const WHEN_AT: u16 = 60;
/// Rows of the selected option's description.
const ABOUT_ROWS: usize = 2;
/// Rows of when its change takes effect.
const EFFECT_ROWS: usize = 2;

const PAGE_COUNT: usize = 3;
const TAB_PICTURE: usize = 0;
const TAB_CONTROLS: usize = 1;
const TAB_UNTESTED: usize = 2;

/// Look sensitivity multiplier presets offered in `F10 -> Controls`.
const SENS_STEPS: &[f32] = &[
    0.20, 0.35, 0.50, 0.75, 1.00, 1.25, 1.50, 2.00, 2.50, 3.00, 4.00, 5.00,
];

/// Rows of the `Controls` tab: MnK options, rebindable actions, and Reset.
#[derive(Clone, Copy, Debug)]
enum ControlRow {
    InputMode,
    ButtonIcons,
    Profile,
    Enabled,
    Sensitivity,
    InvertY,
    WheelInvert,
    VehicleAutoCenter,
    KeyboardDriving,
    Bind(usize),
    ResetDefaults,
}

fn control_rows() -> Vec<ControlRow> {
    let mut rows = vec![
        ControlRow::InputMode,
        ControlRow::ButtonIcons,
        ControlRow::Profile,
        ControlRow::Enabled,
        ControlRow::Sensitivity,
        ControlRow::InvertY,
        ControlRow::WheelInvert,
        ControlRow::VehicleAutoCenter,
        ControlRow::KeyboardDriving,
    ];
    for i in 0..mouse::CONTROLS.len() {
        rows.push(ControlRow::Bind(i));
    }
    rows.push(ControlRow::ResetDefaults);
    rows
}

#[derive(Clone, Copy, Debug)]
struct Rebind {
    control_idx: usize,
    /// Wait for the Enter/A press that started rebinding to be released first.
    wait_release: bool,
}

#[derive(Default)]
pub(super) struct Menu {
    open: bool,
    page: usize,
    /// Per page: the option the cursor is on and the first one shown.
    cursor: [usize; PAGE_COUNT],
    top: [usize; PAGE_COUNT],
    /// While a value is being chosen: its index in the option's picks
    /// (0 the default on settings pages).
    edit: Option<usize>,
    /// While waiting for the user to press a key to rebind.
    rebind: Option<Rebind>,
    /// Ignore navigation keys until the bound key is released after a rebind finishes.
    rebind_swallow: Option<Swallow>,
    /// After the import's file dialog closed: `(started, until)` — the menu and
    /// title get no input until every key has been up for `DIALOG_RELEASE`,
    /// bounded by `started + SWALLOW_MAX` so a stuck key cannot wedge input.
    dialog_release: Option<(Instant, Instant)>,
    /// What was held at the last poll.
    held: u32,
    /// Digital gamepad button bitmask from the current poll (for targeted close swallow).
    last_pad_buttons: u32,
    /// Raw keyboard virtual keys from the current poll (for targeted close swallow).
    last_vks: Vec<u8>,
    /// The direction repeating and when it repeats next.
    repeat: Option<(u32, Instant)>,
    /// Closed, and the title ignores everything held at close until released (bounded by `SWALLOW_MAX`).
    swallow: Option<Swallow>,
    /// A line for the next panel (a confirmation or refused change).
    pub(super) note: Option<String>,
    /// The menu's own file (style, console, see-through and the start
    /// options), as key and value; `None` until read.
    values: Option<std::collections::BTreeMap<String, String>>,
    /// Where the cursor is in the new look.
    pub(super) look: super::look::Place,
    /// Remainder for high-resolution mouse wheels (`WHEEL_DELTA = 120` per step).
    wheel_rem: i32,
}

/// The menu's own file as it stands: read once, then as changed.
fn values(s: &State) -> std::collections::BTreeMap<String, String> {
    s.menu.values.clone().unwrap_or_else(|| super::menu_values(&s.path))
}

/// A value of the menu's own file.
pub(super) fn value(s: &State, key: &str) -> Option<String> {
    match &s.menu.values {
        Some(v) => v.get(key).cloned(),
        None => super::menu_values(&s.path).remove(key),
    }
}

/// Multiple values of the menu's own file set (`None`: taken out) and written once.
pub(super) fn set_values(s: &mut State, updates: &[(&str, Option<&str>)]) {
    let mut v = values(s);
    for &(key, to) in updates {
        match to {
            Some(to) => v.insert(key.to_owned(), to.to_owned()),
            None => v.remove(key),
        };
    }
    let text: String = v.iter().map(|(k, x)| format!("{k} = {x}\n")).collect();
    s.menu.values = Some(v);
    if let Err(e) = save(&super::menu_path(&s.path), &text) {
        println!("settings       menu: menu file not written ({e})");
    }
}

/// A value of the menu's own file set (`None`: taken out) and the file written.
pub(super) fn set_value(s: &mut State, key: &str, to: Option<&str>) {
    set_values(s, &[(key, to)]);
}

/// Whether the classic panel is shown: it is unless the menu file asks for the new look.
pub(super) fn classic(s: &State) -> bool {
    value(s, "style").as_deref() != Some("new")
}

/// The console chosen for the next start (true: Series S).
pub(super) fn series_s(s: &State) -> bool {
    match value(s, "console").as_deref() {
        Some("series-s") => true,
        Some("series-x") => false,
        _ => crate::console::current() == crate::console::Console::SeriesS,
    }
}

/// Whether the command line fixed the console.
pub(super) fn console_fixed() -> bool {
    super::CONSOLE_FROM_COMMAND_LINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The see-through choices of the new look's background, in percent.
pub(super) const SEES: [u8; 9] = [0, 10, 20, 30, 40, 50, 60, 70, 80];
/// Darner's: a fifth of the game shows through.
pub(super) const SEE_DEFAULT: u8 = 20;

/// How much of the game shows through the new look, in percent.
pub(super) fn see(s: &State) -> u8 {
    value(s, "see").and_then(|v| v.parse().ok()).filter(|v| SEES.contains(v)).unwrap_or(SEE_DEFAULT)
}

/// The see-through set to `to` and kept in the menu's file.
pub(super) fn set_see(s: &mut State, to: u8) {
    set_value(s, "see", Some(&to.to_string()));
}

/// The other console for the next start.
pub(super) fn switch_console(s: &mut State) {
    let to = !series_s(s);
    set_value(s, "console", Some(if to { "series-s" } else { "series-x" }));
    println!("settings       menu: console at the next start -> {}", if to { "Series S" } else { "Series X" });
}

/// The other style, kept in its file.
pub(super) fn switch_style(s: &mut State) {
    let to = !classic(s);
    set_value(s, "style", Some(if to { "classic" } else { "new" }));
}

/// The options of a settings page (`TAB_PICTURE` or `TAB_UNTESTED`), by index.
fn on_page(s: &State, page: usize) -> Vec<usize> {
    let target = match page {
        TAB_PICTURE => Page::Picture,
        TAB_UNTESTED => Page::Untested,
        _ => return Vec::new(),
    };
    let mut list: Vec<usize> = (0..s.opts.len())
        .filter(|&i| s.opts[i].def.page == target)
        .collect();
    if page == TAB_UNTESTED {
        list.sort_by_key(|&i| super::look::untested_order(s.opts[i].def.key));
    }
    // The first page ends with the menu's style (the way to the new look) and
    // the export and import of the settings.
    if page == TAB_PICTURE {
        list.extend([STYLE_ROW, EXPORT_ROW, IMPORT_ROW]);
    }
    list
}

/// The menu's style as a row of the classic panel (not one of the options).
const STYLE_ROW: usize = usize::MAX;
/// The settings export and import, rows of the classic panel after the style.
const EXPORT_ROW: usize = usize::MAX - 1;
const IMPORT_ROW: usize = usize::MAX - 2;

/// Whether a row of a page is one of these and no option.
fn special(o: usize) -> bool {
    o >= IMPORT_ROW
}

/// Where `pick` stands in an option's picks: the default first.
pub(super) fn index(pick: Pick) -> usize {
    pick.map_or(0, |i| i + 1)
}

pub(super) fn pick(index: usize) -> Pick {
    index.checked_sub(1)
}

/// Whether the menu is shown (the map's mouse stays out of the way while it is).
pub fn is_open() -> bool {
    super::menu_open()
}

fn nearest_sens_idx(sens: f32) -> usize {
    SENS_STEPS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            ((*a - sens).abs())
                .partial_cmp(&((*b - sens).abs()))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map_or(4, |(i, _)| i)
}

/// How long every key must be up after the import's file dialog closed.
const DIALOG_RELEASE: Duration = Duration::from_millis(300);

/// One poll while the menu waits for the keys to come up after the file
/// dialog: the deadline to keep waiting for, or `None` when it is over. A key
/// down (the dialog's Enter, Esc, a click) puts the deadline off again.
fn release_step(until: Instant, now: Instant, anything: bool) -> Option<Instant> {
    if anything {
        Some(now + DIALOG_RELEASE)
    } else if now >= until {
        None
    } else {
        Some(until)
    }
}

/// Bounded variant of [`release_step`]: caps the post-dialog wait at
/// `started + SWALLOW_MAX` so a stuck key cannot wedge input indefinitely.
fn release_step_bounded(started: Instant, until: Instant, now: Instant, anything: bool) -> Option<Instant> {
    let cap = started + SWALLOW_MAX;
    if now >= cap {
        return None;
    }
    release_step(until.min(cap), now, anything).map(|next| next.min(cap))
}

/// Advances the post-close swallow state when the menu is closed.
/// Returns `(block_title, expired_while_held)` and clears `swallow` once
/// released or past [`SWALLOW_MAX`].
fn post_close_step(
    swallow: &mut Option<Swallow>,
    held: u32,
    pad_buttons: u32,
    raw_vks: &[u8],
    now: Instant,
) -> (bool, bool) {
    let Some(sw) = swallow.as_ref() else {
        return (false, false);
    };
    if sw.active(held, pad_buttons, raw_vks, now) {
        return (true, false);
    }
    let expired_while_held = sw.any_held(held, pad_buttons, raw_vks);
    *swallow = None;
    (false, expired_while_held)
}

/// The menu's share of a poll of the input: `held` menu actions, `pad_buttons`
/// (OR of digital button bitmasks across connected pads, excluding analog
/// stick/trigger drift), and `raw_vks` (currently held keyboard virtual keys).
/// Returns true if the title is to get no input from this poll.
pub fn input_with_state(held: u32, pad_buttons: u32, raw_vks: &[u8]) -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut() else {
        return false;
    };
    let now = Instant::now();
    s.menu.last_pad_buttons = pad_buttons;
    s.menu.last_vks.clear();
    s.menu.last_vks.extend_from_slice(raw_vks);
    // The settings import's file dialog ran on a thread of its own: take its
    // result, and give the title and the menu nothing while it is open.
    if let Some(result) = share::take_picked() {
        let note = share::finish_pick(s, result);
        s.menu.note = Some(note);
        s.menu.held = held;
        s.menu.dialog_release = Some((now, now + DIALOG_RELEASE));
        if s.menu.open {
            show(s);
        }
        return true;
    }
    if share::picking() {
        s.menu.held = held;
        return true;
    }
    if let Some((started, until)) = s.menu.dialog_release {
        let dialog_held = held != 0 || pad_buttons != 0 || !raw_vks.is_empty();
        s.menu.dialog_release = release_step_bounded(started, until, now, dialog_held).map(|next| (started, next));
        // The wait can end by the cap with a key still down: remember it as
        // held, so the next poll does not take it for a fresh press.
        s.menu.held = held;
        return true;
    }
    // While listening for a keybind press, capture the next keyboard key.
    if s.menu.open
        && let Some(mut rb) = s.menu.rebind
    {
        if rb.wait_release {
            let _ = mouse::take_rebind_mouse_vk();
            if (held & CONFIRM) == 0 && raw_vks.is_empty() {
                rb.wait_release = false;
                s.menu.rebind = Some(rb);
            }
            s.menu.held = held;
            return true;
        }
        // Prefer a side/middle mouse button click or non-modifier keyboard key
        // if multiple keys are held at once, while still allowing standalone
        // Shift / Ctrl / Alt bindings.
        let is_modifier = |vk: u8| matches!(vk, 0x10..=0x12 | 0xA0..=0xA5);
        let key_vk = mouse::take_rebind_mouse_vk()
            .or_else(|| {
                raw_vks
                    .iter()
                    .copied()
                    .find(|&vk| vk != 0x79 && !is_modifier(vk))
            })
            .or_else(|| raw_vks.iter().copied().find(|&vk| vk != 0x79));
        if let Some(vk) = key_vk {
            s.menu.rebind = None;
            mouse::set_capturing_rebind(false);
            s.menu.rebind_swallow = Some(Swallow::start(held, pad_buttons, raw_vks, now));
            s.menu.held = held;
            let meta = mouse::CONTROLS[rb.control_idx];
            if vk == 0x1B {
                s.menu.note = Some("Rebind cancelled.".to_owned());
            } else if vk == 0x2E {
                match mouse::clear_control(meta.key) {
                    Ok(path) => {
                        s.menu.note = Some(format!(
                            "Cleared {} (saved to {}).",
                            meta.label,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        s.menu.note = Some(format!("Cleared {} (save failed: {e}).", meta.label));
                    }
                }
            } else {
                match mouse::rebind_control(meta.key, vk) {
                    Ok((name, path)) => {
                        println!(
                            "controls       rebound {} -> {} (written to {})",
                            meta.key,
                            name,
                            path.display()
                        );
                        s.menu.note = Some(format!(
                            "Bound {} -> {name} (saved to {}).",
                            meta.label,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        s.menu.note = Some(format!(
                            "Bound {} live, but could not save controls.ini ({e}).",
                            meta.label
                        ));
                    }
                }
            }
            show(s);
        }
        return true;
    }

    if s.menu.open
        && let Some(ref sw) = s.menu.rebind_swallow
    {
        if !sw.active(held, pad_buttons, raw_vks, now) {
            s.menu.rebind_swallow = None;
            s.menu.held = held;
        } else {
            s.menu.held = held;
            return true;
        }
    }

    let pressed = held & !s.menu.held;
    s.menu.held = held;
    if pressed & FIRST_PERSON != 0
        && let Some(o) = s.opts.iter().position(|o| o.def.target == Target::FirstPerson)
    {
        // Its choices are off, on.
        change(s, o, Some(usize::from(!crate::firstperson::on())));
        if s.menu.open {
            show(s);
        }
    }
    if pressed & TOGGLE != 0 {
        if s.menu.open {
            close(s);
        } else {
            s.menu.open = true;
            s.menu.wheel_rem = 0;
            clear_mouse_queue();
            super::set_menu_open(true);
            s.menu.swallow = None;
            show(s);
        }
        return true;
    }
    if !s.menu.open {
        let snapshot = s.menu.swallow.as_ref().map(|sw| (sw.actions, sw.pad_buttons));
        let (block, expired_while_held) = post_close_step(&mut s.menu.swallow, held, pad_buttons, raw_vks, now);
        if expired_while_held && let Some((actions, sw_pad)) = snapshot {
            tracing::warn!(
                actions = held & actions,
                pad_buttons = pad_buttons & sw_pad,
                "settings menu: post-close input swallow expired after {} ms with closing input still held",
                SWALLOW_MAX.as_millis()
            );
        }
        return block;
    }
    let mut act = pressed;
    match s.menu.repeat {
        _ if pressed & DIRECTIONS != 0 => {
            let d = pressed & DIRECTIONS;
            s.menu.repeat = Some((d & d.wrapping_neg(), now + REPEAT_AFTER));
        }
        Some((d, _)) if held & d == 0 => s.menu.repeat = None,
        Some((d, at)) if now >= at => {
            act |= d;
            s.menu.repeat = Some((d, now + REPEAT_EVERY));
        }
        _ => {}
    }
    let mut dirty = false;
    if act != 0 {
        act_on(s, act);
        dirty = true;
    }
    if s.menu.open && drain_mouse(s) {
        dirty = true;
    }
    if dirty && s.menu.open {
        show(s);
    }
    true
}

fn drain_mouse(s: &mut State) -> bool {
    let mut changed = false;
    let events: Vec<MouseEvent> = {
        let mut q = MOUSE_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    };
    for ev in events {
        if !s.menu.open {
            break;
        }
        match ev {
            MouseEvent::LeftClick(nx, ny) => {
                if !classic(s) {
                    changed |= super::look::on_mouse_click(s, nx, ny);
                } else {
                    changed |= classic_mouse_click(s, nx, ny);
                }
            }
            MouseEvent::RightClick => {
                s.menu.look.pad = false;
                act_on(s, BACK);
                changed = true;
            }
            MouseEvent::Wheel(delta) => {
                s.menu.look.pad = false;
                s.menu.wheel_rem = s.menu.wheel_rem.saturating_add(i32::from(delta));
                let mut steps = 0i32;
                while s.menu.wheel_rem >= 120 {
                    s.menu.wheel_rem -= 120;
                    steps += 1;
                }
                while s.menu.wheel_rem <= -120 {
                    s.menu.wheel_rem += 120;
                    steps -= 1;
                }
                if steps == 0 && delta != 0 {
                    // Single small precision-touchpad/smooth-wheel notch: step once on sign.
                    steps = i32::from(delta.signum());
                    s.menu.wheel_rem = 0;
                }
                let dir = if steps > 0 { UP } else { DOWN };
                for _ in 0..steps.unsigned_abs().min(5) {
                    if !s.menu.open {
                        break;
                    }
                    act_on(s, dir);
                    changed = true;
                }
            }
        }
    }
    changed
}

fn classic_hit_row_col(nx: f32, ny: f32) -> Option<(usize, i32)> {
    let layout = overlay::middle_layout()?;
    let grid = layout.grid?;
    let [x0, y0, x1, y1] = layout.rect;
    let rw = x1 - x0;
    let rh = y1 - y0;
    if rw <= 0.0 || rh <= 0.0 || nx < x0 || nx > x1 || ny < y0 || ny > y1 {
        return None;
    }
    let u = (nx - x0) / rw;
    let v = (ny - y0) / rh;
    let row_idx = grid.rows.iter().position(|&(ry0, ry1)| v >= ry0 && v < ry1)?;
    let col = if grid.col_w_u > 0.0 {
        ((u - grid.margin_u) / grid.col_w_u).floor() as i32
    } else {
        0
    };
    Some((row_idx, col))
}

fn classic_list_len(s: &State, page: usize) -> usize {
    if page == TAB_CONTROLS {
        control_rows().len()
    } else {
        on_page(s, page).len()
    }
}

fn classic_mouse_click(s: &mut State, nx: f32, ny: f32) -> bool {
    let Some((row_idx, col)) = classic_hit_row_col(nx, ny) else {
        return false;
    };
    // Row 0: title bar tabs (`[Picture] [Controls] [Untested]`).
    if row_idx == 0 {
        for (i, (c0, c1)) in classic_tab_columns().into_iter().enumerate() {
            if col >= i32::from(c0) && col < i32::from(c1) {
                if s.menu.page != i || s.menu.edit.is_some() {
                    s.menu.page = i;
                    s.menu.edit = None;
                    s.menu.note = None;
                    return true;
                }
                return false;
            }
        }
        return false;
    }
    if !(3..3 + VISIBLE).contains(&row_idx) {
        return false;
    }
    let page = s.menu.page;
    let target = s.menu.top[page] + (row_idx - 3);
    let len = classic_list_len(s, page);
    if target >= len {
        return false;
    }
    if s.menu.edit.is_some() {
        if s.menu.cursor[page] != target {
            s.menu.edit = None;
            s.menu.cursor[page] = target;
            s.menu.note = None;
            return true;
        }
        if col >= i32::from(VALUE_AT) && col < i32::from(VALUE_AT + 3) {
            act_on(s, LEFT);
        } else if col >= i32::from(WHEN_AT.saturating_sub(4)) && col < i32::from(WHEN_AT) {
            act_on(s, RIGHT);
        } else {
            act_on(s, CONFIRM);
        }
        return true;
    }
    let was_selected = s.menu.cursor[page] == target;
    s.menu.cursor[page] = target;
    if was_selected || col >= i32::from(VALUE_AT) {
        act_on(s, CONFIRM);
    } else {
        s.menu.note = None;
    }
    true
}

pub(super) fn close(s: &mut State) {
    s.menu.open = false;
    s.menu.look.choosing = None;
    s.menu.wheel_rem = 0;
    clear_mouse_queue();
    super::look::clear_hits();
    super::set_menu_open(false);
    s.menu.edit = None;
    s.menu.rebind = None;
    s.menu.rebind_swallow = None;
    s.menu.dialog_release = None;
    mouse::set_capturing_rebind(false);
    s.menu.repeat = None;
    s.menu.note = None;
    s.menu.swallow = Some(Swallow::start(
        s.menu.held,
        s.menu.last_pad_buttons,
        &s.menu.last_vks,
        Instant::now(),
    ));
    overlay::hide();
}

fn keep_cursor_in_view(s: &mut State) {
    let page = s.menu.page;
    let at = s.menu.cursor[page];
    let top = &mut s.menu.top[page];
    if at < *top {
        *top = at;
    } else if at >= *top + VISIBLE {
        *top = at + 1 - VISIBLE;
    }
}

fn act_on(s: &mut State, act: u32) {
    if !classic(s) {
        super::look::act_on(s, act);
        return;
    }
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        act_on_controls(s, act);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let Some(&o) = list.get(at) else { return };
    s.menu.note = None;
    if o == STYLE_ROW && act & CONFIRM != 0 {
        switch_style(s);
        return;
    }
    if o == EXPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::export(s));
        return;
    }
    if o == IMPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::start_import(s));
        return;
    }
    if let Some(e) = s.menu.edit.filter(|_| !special(o)) {
        let n = s.opts[o].def.choices.len() + 1;
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            change(s, o, pick(e));
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }
    if act & UP != 0 {
        s.menu.cursor[page] = (at + list.len() - 1) % list.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[page] = (at + 1) % list.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 && !special(o) {
        match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
            Some(var) => {
                s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
            }
            None => s.menu.edit = Some(index(s.opts[o].wanted)),
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

fn start_choice_count(key: &str, fallback: usize) -> usize {
    super::extra::start(key).map_or(fallback, |i| super::extra::STARTS[i].values.len())
}

fn start_edit_choice_text(key: &str, idx: usize) -> String {
    super::extra::start(key)
        .and_then(|i| super::extra::STARTS[i].values.get(idx))
        .map(|v| super::extra::name(v.1).to_owned())
        .unwrap_or_default()
}

fn start_row_info(
    s: &State,
    key: &str,
    when_tag: &'static str,
    label_key: &'static str,
    about_key: &'static str,
) -> (&'static str, String, &'static str, &'static str) {
    let Some(i) = super::extra::start(key) else {
        return ("", String::new(), "env", "");
    };
    let o = &super::extra::STARTS[i];
    let at = super::extra::current(s, i);
    let tag = if super::extra::fixed(i) { "env" } else { when_tag };
    (
        larp_core::i18n::text(label_key),
        super::extra::name(o.values[at].1).to_owned(),
        tag,
        larp_core::i18n::text(about_key),
    )
}

fn control_choice_count(row: ControlRow) -> usize {
    match row {
        ControlRow::InputMode => start_choice_count("controls", 3),
        ControlRow::ButtonIcons => start_choice_count("prompts", 4),
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert
        | ControlRow::KeyboardDriving
        | ControlRow::ResetDefaults => 2,
        ControlRow::VehicleAutoCenter | ControlRow::Profile => 3,
        ControlRow::Sensitivity => SENS_STEPS.len(),
        ControlRow::Bind(_) => 0,
    }
}

fn control_current_edit_idx(s: &State, row: ControlRow) -> usize {
    match row {
        ControlRow::InputMode => {
            super::extra::start("controls").map_or(0, |i| super::extra::current(s, i))
        }
        ControlRow::ButtonIcons => {
            super::extra::start("prompts").map_or(0, |i| super::extra::current(s, i))
        }
        ControlRow::Profile => mouse::Profile::ALL
            .iter()
            .position(|&p| p == mouse::profile())
            .unwrap_or(0),
        ControlRow::Enabled => usize::from(mouse::live_enabled()),
        ControlRow::Sensitivity => nearest_sens_idx(mouse::look_sensitivity()),
        ControlRow::InvertY => usize::from(mouse::look_invert_y()),
        ControlRow::WheelInvert => usize::from(mouse::wheel_invert()),
        ControlRow::VehicleAutoCenter => match mouse::vehicle_auto_center_mode() {
            mouse::AutoCenterMode::Off => 0,
            mouse::AutoCenterMode::Auto => 1,
            mouse::AutoCenterMode::On => 2,
        },
        ControlRow::KeyboardDriving => usize::from(mouse::keyboard_driving_wanted()),
        ControlRow::ResetDefaults => 0,
        ControlRow::Bind(_) => 0,
    }
}

fn control_edit_choice_text(row: ControlRow, idx: usize) -> String {
    match row {
        ControlRow::InputMode => start_edit_choice_text("controls", idx),
        ControlRow::ButtonIcons => start_edit_choice_text("prompts", idx),
        ControlRow::Profile => mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)]
            .label()
            .to_owned(),
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert => {
            if idx == 0 {
                "off".to_owned()
            } else {
                "on".to_owned()
            }
        }
        ControlRow::KeyboardDriving => larp_core::i18n::text(if idx == 0 {
            "menu.choice.off"
        } else {
            "menu.choice.on"
        })
        .to_owned(),
        ControlRow::VehicleAutoCenter => match idx {
            0 => "off".to_owned(),
            1 => "auto (1.5s)".to_owned(),
            _ => "on".to_owned(),
        },
        ControlRow::Sensitivity => format!("{:.2}", SENS_STEPS[idx.min(SENS_STEPS.len() - 1)]),
        ControlRow::ResetDefaults => match idx {
            1 => "Classic PC".to_owned(),
            _ => "cancel".to_owned(),
        },
        ControlRow::Bind(_) => String::new(),
    }
}

fn apply_control_edit(s: &mut State, row: ControlRow, idx: usize) {
    let res = match row {
        ControlRow::InputMode | ControlRow::ButtonIcons => {
            let (key, label_key, suffix) = match row {
                ControlRow::InputMode => (
                    "controls",
                    "look.start.controls.label",
                    "live; button icons update on restart",
                ),
                _ => (
                    "prompts",
                    "look.start.prompts.label",
                    larp_core::i18n::text("look.console.next"),
                ),
            };
            let Some(i) = super::extra::start(key) else {
                return;
            };
            if super::extra::fixed(i) {
                s.menu.note = Some(larp_core::i18n::text("look.start.fixed").to_owned());
                return;
            }
            if super::extra::current(s, i) != idx {
                super::extra::set(s, i, idx);
            }
            let choice = start_edit_choice_text(key, idx);
            s.menu.note = Some(format!(
                "{} -> {choice} ({suffix})",
                larp_core::i18n::text(label_key)
            ));
            return;
        }
        ControlRow::Profile => {
            let p = mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)];
            if p == mouse::profile() {
                return;
            }
            mouse::set_profile(p).map(|path| {
                format!(
                    "Controls profile -> {} ({}){}",
                    p.label(),
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    if p == mouse::Profile::Custom {
                        ": bindings kept."
                    } else {
                        ": all bindings replaced."
                    }
                )
            })
        }
        ControlRow::Enabled => {
            let on = idx != 0;
            mouse::set_live_enabled(on).map(|p| {
                format!(
                    "Mouse & keyboard -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::Sensitivity => {
            let sens = SENS_STEPS[idx.min(SENS_STEPS.len() - 1)];
            mouse::set_sensitivity(sens).map(|p| {
                format!(
                    "Mouse sensitivity -> {sens:.2} ({})",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::InvertY => {
            let on = idx != 0;
            mouse::set_invert_y(on).map(|p| {
                format!(
                    "Invert mouse Y -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::WheelInvert => {
            let on = idx != 0;
            mouse::set_wheel_invert(on).map(|p| {
                format!(
                    "Invert wheel scroll -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::VehicleAutoCenter => {
            let mode = match idx {
                0 => mouse::AutoCenterMode::Off,
                1 => mouse::AutoCenterMode::Auto,
                _ => mouse::AutoCenterMode::On,
            };
            mouse::set_vehicle_auto_center_mode(mode).map(|p| {
                format!(
                    "Vehicle auto-center -> {} ({})",
                    mode.as_str(),
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::KeyboardDriving => {
            let on = idx != 0;
            mouse::set_keyboard_driving(on).map(|p| {
                let value = larp_core::i18n::text(if on { "menu.choice.on" } else { "menu.choice.off" });
                let file = p.file_name().unwrap_or_default().to_string_lossy();
                larp_core::i18n::format(
                    "controls.saved.keyboard_driving",
                    &[&value, &file],
                )
            })
        }
        ControlRow::ResetDefaults => match idx {
            1 => mouse::reset_defaults().map(|p| {
                format!(
                    "Reset all controls to Classic PC defaults ({}).",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            }),
            _ => return,
        },
        ControlRow::Bind(_) => return,
    };
    match res {
        Ok(msg) => {
            println!("controls       menu: {msg}");
            s.menu.note = Some(msg);
        }
        Err(e) => {
            s.menu.note = Some(format!(
                "Applied live, but failed to save controls.ini ({e})."
            ));
        }
    }
}

/// Changes keyboard driving from either menu style. The hook reads this
/// preference at title startup, so the row is marked as restart-required.
pub(super) fn set_keyboard_driving(s: &mut State, on: bool) {
    apply_control_edit(s, ControlRow::KeyboardDriving, usize::from(on));
}

fn act_on_controls(s: &mut State, act: u32) {
    let rows = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(rows.len().saturating_sub(1));
    let Some(&cur) = rows.get(at) else { return };
    s.menu.note = None;

    if let Some(e) = s.menu.edit {
        let n = control_choice_count(cur);
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            apply_control_edit(s, cur, e);
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }

    if act & UP != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + rows.len() - 1) % rows.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + 1) % rows.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 {
        match cur {
            ControlRow::InputMode => {
                if super::extra::start("controls").is_some_and(super::extra::fixed) {
                    s.menu.note = Some(larp_core::i18n::text("look.start.fixed").to_owned());
                } else {
                    s.menu.edit = Some(control_current_edit_idx(s, cur));
                }
            }
            ControlRow::ButtonIcons => {
                if super::extra::start("prompts").is_some_and(super::extra::fixed) {
                    s.menu.note = Some(larp_core::i18n::text("look.start.fixed").to_owned());
                } else {
                    s.menu.edit = Some(control_current_edit_idx(s, cur));
                }
            }
            ControlRow::Enabled if mouse::controls_mode() == mouse::ControlsMode::Pad => {
                let msg = if super::extra::start("controls").is_some_and(super::extra::fixed) {
                    "Fixed by LARP_CONTROLS=pad in the environment: not changed here."
                } else {
                    "Disabled while Input mode is Gamepad. Change Input mode above to Auto or Mouse & keyboard."
                };
                s.menu.note = Some(msg.to_owned());
            }
            ControlRow::Bind(control_idx) => {
                mouse::set_capturing_rebind(true);
                s.menu.rebind = Some(Rebind {
                    control_idx,
                    wait_release: true,
                });
                s.menu.note = Some(
                    "Press any keyboard key or Mouse3/4/5 (Esc cancels, Del clears).".to_owned(),
                );
            }
            _ => {
                s.menu.edit = Some(control_current_edit_idx(s, cur));
            }
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

fn stage_opt_change(opt: &mut super::Opt, file: &mut file::File, live: bool, to: Pick) -> String {
    let def = opt.def;
    opt.wanted = to;
    let text = to.map_or("default", |i| def.choices[i].text);
    file.set(def.key, text, def.page);
    match opt.when(live) {
        w @ (When::Now | When::Reset) if !def.target.in_block() => {
            opt.running = to;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now {
                "at once, by the layer"
            } else {
                "at the title's frame reset, which the layer asks for"
            }
            .to_owned()
        }
        w @ (When::Now | When::Reset) => {
            opt.queued = Some(to);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now {
                "at once"
            } else {
                "at once, by the title's frame reset"
            }
            .to_owned()
        }
        When::Start(why) => format!("at the next start ({why})"),
    }
}

/// Applies a batch of option changes, writes the settings file once, and
/// forwards every live/queued update identically to [`change`]. Returns how
/// many options changed.
pub(super) fn change_many(s: &mut State, changes: &[(usize, Pick)]) -> usize {
    let mut changed = 0usize;
    for &(o, to) in changes {
        let opt = &mut s.opts[o];
        if opt.wanted == to {
            continue;
        }
        changed += 1;
        let _ = stage_opt_change(opt, &mut s.file, s.live, to);
    }
    if changed == 0 {
        return 0;
    }
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => format!("not written to {} ({e})", s.path.display()),
    };
    println!("settings       menu: applied {changed} batched option changes; {saved}");
    changed
}

/// The file's value of option `o` becomes `to`: written to the file at
/// once, and given to the title at once or at the next start.
pub(super) fn change(s: &mut State, o: usize, to: Pick) {
    let opt = &mut s.opts[o];
    if opt.wanted == to {
        return;
    }
    let (was, def) = (opt.text(opt.wanted), opt.def);
    let when = stage_opt_change(opt, &mut s.file, s.live, to);
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => format!("not written to {} ({e})", s.path.display()),
    };
    println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        s.opts[o].text(to)
    );
}

/// Words / characters of `text` in lines of at most `width` display columns.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut col = 0usize;
    let mut is_first_word = true;
    for word in text.split_whitespace() {
        let word_w = larp_core::i18n::display_width(word);
        let need_space = usize::from(!is_first_word && col > 0);
        if col > 0 && col + need_space + word_w <= width {
            let line = lines.last_mut().expect("one line at least");
            if need_space > 0 {
                line.push(' ');
                col += 1;
            }
            line.push_str(word);
            col += word_w;
        } else if word_w <= width {
            if col > 0 {
                lines.push(String::new());
            }
            let line = lines.last_mut().expect("one line at least");
            line.push_str(word);
            col = word_w;
        } else {
            // Long CJK run or unspaced token: break on char boundaries by display width.
            if col > 0 && need_space > 0 {
                let first_cw = word.chars().next().map_or(1, larp_core::i18n::char_width);
                if col + 1 + first_cw <= width {
                    lines.last_mut().expect("one line at least").push(' ');
                    col += 1;
                } else {
                    lines.push(String::new());
                    col = 0;
                }
            }
            for ch in word.chars() {
                let cw = larp_core::i18n::char_width(ch);
                if col > 0 && col + cw > width {
                    lines.push(String::new());
                    col = 0;
                }
                lines.last_mut().expect("one line at least").push(ch);
                col += cw;
            }
        }
        is_first_word = false;
    }
    lines
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span {
        column,
        text: text.into(),
        tone,
    }
}

fn row(band: Band, spans: Vec<Span>) -> Row {
    Row { band, spans }
}

fn rule() -> Row {
    row(Band::Rule, Vec::new())
}

fn when_text(when: When) -> (&'static str, Tone) {
    match when {
        When::Now => (larp_core::i18n::text("menu.when.now"), Tone::Now),
        When::Reset => (larp_core::i18n::text("menu.when.reset"), Tone::Now),
        When::Start(_) => (larp_core::i18n::text("menu.when.start"), Tone::Later),
    }
}

pub(super) fn setting_label(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.label", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.label)
}

pub(super) fn setting_about(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.about", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.about)
}

fn classic_tab_names() -> [&'static str; PAGE_COUNT] {
    [
        larp_core::i18n::text("menu.page.picture"),
        larp_core::i18n::lookup("menu.page.controls").unwrap_or("Controls"),
        larp_core::i18n::text("menu.page.untested"),
    ]
}

fn classic_tab_columns() -> [(u16, u16); PAGE_COUNT] {
    let page_names = classic_tab_names();
    let tabs_width: u16 = page_names
        .iter()
        .map(|name| larp_core::i18n::display_width(name) as u16 + 4)
        .sum();
    let mut column = (COLUMNS - 2).saturating_sub(tabs_width);
    let mut cols = [(0u16, 0u16); PAGE_COUNT];
    for (i, name) in page_names.iter().enumerate() {
        let width = larp_core::i18n::display_width(name) as u16 + 4;
        cols[i] = (column, column + width);
        column += width;
    }
    cols
}

fn title_row(page: usize) -> Row {
    let mut title = vec![span(1, larp_core::i18n::text("menu.title"), Tone::Heading)];
    let page_names = classic_tab_names();
    let cols = classic_tab_columns();
    for (i, name) in page_names.iter().enumerate() {
        let tone = if i == page { Tone::Value } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        title.push(span(cols[i].0, text, tone));
    }
    row(Band::Title, title)
}

fn control_row_info(
    s: &State,
    item: ControlRow,
) -> (&'static str, String, &'static str, &'static str) {
    let on_off = |v: bool| if v { "on".to_owned() } else { "off".to_owned() };
    match item {
        ControlRow::InputMode => start_row_info(
            s,
            "controls",
            "now",
            "look.start.controls.label",
            "look.start.controls.about",
        ),
        ControlRow::ButtonIcons => start_row_info(
            s,
            "prompts",
            "restart",
            "look.start.prompts.label",
            "look.start.prompts.about",
        ),
        ControlRow::Profile => (
            "Controls profile",
            mouse::profile().label().to_owned(),
            "preset",
            "Classic PC is the default. Shift runs, Ctrl crouches, and middle click switches panels while Tab is held. Picking a preset replaces every binding.",
        ),
        ControlRow::Enabled => (
            "Mouse & keyboard",
            on_off(mouse::live_enabled()),
            if mouse::controls_mode() == mouse::ControlsMode::Pad {
                if super::extra::start("controls").is_some_and(super::extra::fixed) {
                    "env"
                } else {
                    "pad"
                }
            } else {
                "now"
            },
            "Enable PC mouse & keyboard input (switch Input mode above to Auto/M&K when in Gamepad mode).",
        ),
        ControlRow::Sensitivity => (
            "Mouse sensitivity",
            format!("{:.2}", mouse::look_sensitivity()),
            "now",
            "Mouse look speed multiplier (works for both stick and direct camera; [ and ] adjust live).",
        ),
        ControlRow::InvertY => (
            "Invert mouse Y",
            on_off(mouse::look_invert_y()),
            "now",
            "Invert vertical mouse camera look.",
        ),
        ControlRow::WheelInvert => (
            "Invert wheel scroll",
            on_off(mouse::wheel_invert()),
            "now",
            "Reverse scroll wheel direction for weapon/radio cycling.",
        ),
        ControlRow::VehicleAutoCenter => (
            "Vehicle auto-center",
            match mouse::vehicle_auto_center_mode() {
                mouse::AutoCenterMode::Off => "off".to_owned(),
                mouse::AutoCenterMode::Auto => "auto (1.5s)".to_owned(),
                mouse::AutoCenterMode::On => "on".to_owned(),
            },
            if crate::vehicle::auto_center_hook_active() {
                "now"
            } else {
                "restart"
            },
            "Vehicle camera auto-center: on (stock), auto (1.5s mouse hold), or off (F8 cycles live when hooked).",
        ),
        ControlRow::KeyboardDriving => (
            larp_core::i18n::text("controls.keyboard_driving.label"),
            larp_core::i18n::text(if mouse::keyboard_driving_wanted() { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
            if mouse::keyboard_driving_wanted() == crate::vehicle::keyboard_driving() {
                "now"
            } else {
                "restart"
            },
            larp_core::i18n::text("controls.about.keyboard_driving"),
        ),
        ControlRow::Bind(i) => {
            let m = mouse::CONTROLS[i];
            (m.label, mouse::format_binding(m.key), "rebind", m.about)
        }
        ControlRow::ResetDefaults => (
            "Reset / Preset",
            "choose...".to_owned(),
            "action",
            "Reset to the Classic PC layout and default mouse settings.",
        ),
    }
}

fn show_controls(s: &State) {
    let list = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(list.len().saturating_sub(1));
    let top = s.menu.top[TAB_CONTROLS];
    let mut rows = Vec::new();
    rows.push(title_row(TAB_CONTROLS));
    rows.push(row(
        Band::Plain,
        vec![
            span(
                1,
                "Live Mouse & Keyboard settings (saved to controls.ini).",
                Tone::Dim,
            ),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());

    for slot in 0..VISIBLE {
        let Some(&item) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        let (label, value, tag, _) = control_row_info(s, item);
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, label, label_tone)];
        let tag_tone = match tag {
            "env" | "pad" => Tone::Fixed,
            "restart" => Tone::Later,
            _ => Tone::Now,
        };
        if selected && s.menu.rebind.is_some() {
            spans.push(span(VALUE_AT, "[ Press key... ]", Tone::Later));
            spans.push(span(WHEN_AT, "listening", Tone::Later));
        } else if selected && let Some(e) = s.menu.edit {
            spans.push(span(
                VALUE_AT,
                format!("< {} >", control_edit_choice_text(item, e)),
                Tone::Value,
            ));
            spans.push(span(WHEN_AT, tag, tag_tone));
        } else {
            spans.push(span(VALUE_AT, value, Tone::Value));
            spans.push(span(WHEN_AT, tag, tag_tone));
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }

    rows.push(rule());
    let selected_about = list
        .get(at)
        .map(|&item| control_row_info(s, item).3)
        .unwrap_or("");
    let mut about = wrap(selected_about, (COLUMNS - 2) as usize);
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }

    let effect_text = if s.menu.rebind.is_some() {
        "Press any keyboard key or Mouse3/4/5 to bind. Esc cancels; Delete clears the binding.".to_owned()
    } else if let Some(ControlRow::Bind(i)) = list.get(at).copied() {
        format!(
            "Default: {}. Applies immediately and updates controls.ini (keycap prompts update on restart).",
            mouse::CONTROLS[i].default_text
        )
    } else {
        "Applies immediately and updates controls.ini. Hotkeys while captured: [ / ] adjust sensitivity."
            .to_owned()
    };
    let mut effect = wrap(&effect_text, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(
            Band::Plain,
            vec![span(
                1,
                line,
                if s.menu.rebind.is_some() {
                    Tone::Later
                } else {
                    Tone::Now
                },
            )],
        ));
    }

    let max_status = (COLUMNS - 2) as usize;
    let mut status = s
        .menu
        .note
        .clone()
        .unwrap_or_else(|| format!("File: {}", mouse::controls_path().display()));
    if status.len() > max_status {
        let keep = max_status.saturating_sub(3);
        let tail: String = status
            .chars()
            .rev()
            .take(keep)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        status = format!("...{tail}");
    }
    rows.push(row(Band::Plain, vec![span(1, status, Tone::Later)]));
    rows.push(rule());
    let hints = if s.menu.rebind.is_some() {
        "Press new key/Mouse3-5   Esc cancel   Delete clear"
    } else if s.menu.edit.is_some() {
        "Left/Right choose   A/Enter set   B/Esc cancel"
    } else {
        "Up/Down move  Left/Right tab  Enter edit/rebind  Esc close  F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// The menu as it stands, shown from the next present: the new look, or
/// the classic panel if it is chosen or the new look cannot be painted.
fn show(s: &State) {
    if !classic(s) && super::look::show(s) {
        return;
    }
    show_classic(s);
}

/// The classic panel for the menu as it stands.
fn show_classic(s: &State) {
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        show_controls(s);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let top = s.menu.top[page];
    let mut rows = Vec::new();
    rows.push(title_row(page));
    let about_page = match page {
        TAB_PICTURE => larp_core::i18n::text("menu.page_about.picture"),
        _ => larp_core::i18n::text("menu.page_about.untested"),
    };
    rows.push(row(
        Band::Plain,
        vec![
            span(1, about_page, Tone::Dim),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let Some(&o) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        if special(o) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let (label, value, when) = match o {
                STYLE_ROW => ("look.menu_style.label", "look.menu_style.classic", "menu.when.now"),
                EXPORT_ROW => ("look.share.export.label", "look.share.export.value", "menu.when.now"),
                _ => ("look.share.import.label", "look.share.import.value", "menu.when.now"),
            };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, larp_core::i18n::text(label), tone),
                    span(VALUE_AT, larp_core::i18n::text(value), Tone::Value),
                    span(WHEN_AT, larp_core::i18n::text(when), Tone::Now),
                ],
            ));
            continue;
        }
        let opt = &s.opts[o];
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, setting_label(opt.def), label_tone)];
        match (&opt.env, s.menu.edit.filter(|_| selected)) {
            (Some((text, _)), _) => {
                spans.push(span(VALUE_AT, text.clone(), Tone::Fixed));
                spans.push(span(
                    WHEN_AT,
                    larp_core::i18n::text("menu.when.env"),
                    Tone::Fixed,
                ));
            }
            (None, Some(e)) => {
                spans.push(span(
                    VALUE_AT,
                    format!("< {} >", opt.display_text(pick(e))),
                    Tone::Value,
                ));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
            (None, None) => {
                spans.push(span(VALUE_AT, opt.display_text(opt.wanted), Tone::Value));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
        }
        // A value longer than its column: the when-column gives way to it.
        if spans.iter().any(|sp| sp.column == VALUE_AT && larp_core::i18n::display_width(&sp.text) as u16 >= WHEN_AT - VALUE_AT) {
            spans.retain(|sp| sp.column != WHEN_AT);
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }
    rows.push(rule());
    let special_row = list.get(at).copied().filter(|&o| special(o));
    let selected = list.get(at).filter(|&&o| !special(o)).map(|&o| &s.opts[o]);
    let mut about = match (selected, special_row) {
        (Some(o), _) => wrap(setting_about(o.def), (COLUMNS - 2) as usize),
        (None, Some(STYLE_ROW)) => wrap(larp_core::i18n::text("look.menu_style.about"), (COLUMNS - 2) as usize),
        (None, Some(EXPORT_ROW)) => wrap(&larp_core::i18n::format("look.share.export.about", &[&share::FILE_NAME]), (COLUMNS - 2) as usize),
        (None, Some(_)) => wrap(larp_core::i18n::text("look.share.import.about"), (COLUMNS - 2) as usize),
        (None, None) => Vec::new(),
    };
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone, state_line) = match selected {
        Some(o) => match (&o.env, o.def.env) {
            (Some((text, _)), Some(var)) => (
                larp_core::i18n::format("menu.effect.env", &[&var, text]),
                Tone::Fixed,
                String::new(),
            ),
            _ => {
                let when = o.when(s.live);
                let tone = if matches!(when, When::Now | When::Reset) {
                    Tone::Now
                } else {
                    Tone::Later
                };
                let running = if o.wanted != o.running && !matches!(when, When::Now | When::Reset) {
                    larp_core::i18n::format("menu.status.this_run", &[&o.display_text(o.running)])
                } else {
                    super::ours_status(o.def.target)
                };
                (file::when_localized(when), tone, running)
            }
        },
        None => (String::new(), Tone::Dim, String::new()),
    };
    let mut effect = wrap(&effect, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, effect_tone)]));
    }
    let line = s.menu.note.clone().unwrap_or(state_line);
    rows.push(row(Band::Plain, vec![span(1, line, Tone::Later)]));
    if s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block()) {
        let last = rows.len() - 1;
        rows[last] = row(
            Band::Plain,
            vec![span(
                1,
                larp_core::i18n::text("menu.status.no_hooks"),
                Tone::Fixed,
            )],
        );
    }
    rows.push(rule());
    let hints = if s.menu.edit.is_some() {
        larp_core::i18n::text("menu.hints.edit")
    } else {
        larp_core::i18n::text("menu.hints.browse")
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(dir: &std::path::Path) -> State {
        std::fs::create_dir_all(dir).unwrap();
        let settings_path = dir.join("settings.ini");
        let default_ini = file::default_text();
        std::fs::write(&settings_path, &default_ini).unwrap();
        let file = file::File::parse(&default_ini);
        let opts = larp_game::settings::SETTINGS
            .iter()
            .map(|def| super::super::Opt {
                def,
                wanted: None,
                running: None,
                queued: None,
                title: None,
                env: None,
            })
            .collect();
        State {
            path: settings_path,
            file,
            opts,
            menu: Menu::default(),
            manager: None,
            live: false,
            applied: false,
        }
    }

    #[test]
    fn set_values_updates_and_removes_multiple_keys_in_one_write() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-menu-set-values-{}-{stamp}", std::process::id()));
        let mut s = test_state(&dir);

        set_values(&mut s, &[("a", Some("1")), ("b", Some("2")), ("c", Some("3"))]);
        assert_eq!(value(&s, "a").as_deref(), Some("1"));
        assert_eq!(value(&s, "b").as_deref(), Some("2"));
        assert_eq!(value(&s, "c").as_deref(), Some("3"));

        set_values(&mut s, &[("a", Some("10")), ("b", None), ("d", Some("4"))]);
        assert_eq!(value(&s, "a").as_deref(), Some("10"));
        assert_eq!(value(&s, "b"), None);
        assert_eq!(value(&s, "c").as_deref(), Some("3"));
        assert_eq!(value(&s, "d").as_deref(), Some("4"));

        let disk = std::fs::read_to_string(super::super::menu_path(&s.path)).unwrap();
        assert_eq!(disk, "a = 10\nc = 3\nd = 4\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn change_many_batches_file_writes_and_skips_unchanged_options() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-menu-change-many-{}-{stamp}", std::process::id()));
        let mut s = test_state(&dir);

        let lod_idx = s.opts.iter().position(|o| o.def.key == "object_detail_distance").unwrap();
        let water_idx = s.opts.iter().position(|o| o.def.key == "water_quality").unwrap();
        let lod_half = super::super::parse(s.opts[lod_idx].def, "0.5").unwrap();
        let water_low = super::super::parse(s.opts[water_idx].def, "low").unwrap();

        assert_eq!(change_many(&mut s, &[(lod_idx, None), (water_idx, None)]), 0);
        assert_eq!(change_many(&mut s, &[(lod_idx, lod_half), (water_idx, water_low)]), 2);
        assert_eq!(change_many(&mut s, &[(lod_idx, lod_half), (water_idx, None)]), 1);

        let disk = std::fs::read_to_string(&s.path).unwrap();
        assert!(disk.contains("object_detail_distance = 0.5"));
        assert!(disk.contains("water_quality = default"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn change_many_live_state_matches_change_semantics_and_requeues_default_taa() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir_batch = std::env::temp_dir().join(format!(
            "larp-menu-change-many-live-batch-{}-{stamp}",
            std::process::id()
        ));
        let dir_single = std::env::temp_dir().join(format!(
            "larp-menu-change-many-live-single-{}-{stamp}",
            std::process::id()
        ));
        let mut s_batch = test_state(&dir_batch);
        let mut s_single = test_state(&dir_single);
        s_batch.live = true;
        s_single.live = true;

        let opt_idx = |s: &State, key: &str| s.opts.iter().position(|o| o.def.key == key).unwrap();
        let parse_pick = |s: &State, idx: usize, raw: &str| {
            super::super::parse(s.opts[idx].def, raw).unwrap()
        };

        let sharpen_idx = opt_idx(&s_batch, "upscaler_sharpening");
        let lod_idx = opt_idx(&s_batch, "object_detail_distance");
        let shadow_idx = opt_idx(&s_batch, "shadow_soft_shadows");
        let res_idx = opt_idx(&s_batch, "resolution");
        let upscaler_idx = opt_idx(&s_batch, "upscaler");
        let taa_idx = opt_idx(&s_batch, "taa");

        let sharpen_half = parse_pick(&s_batch, sharpen_idx, "0.5");
        let lod_half = parse_pick(&s_batch, lod_idx, "0.5");
        let shadow_high = parse_pick(&s_batch, shadow_idx, "high");
        let res_1080p = parse_pick(&s_batch, res_idx, "1920x1080");
        let upscaler_fsr = parse_pick(&s_batch, upscaler_idx, "fsr");
        let upscaler_dlss = parse_pick(&s_batch, upscaler_idx, "dlss");
        let taa_on = parse_pick(&s_batch, taa_idx, "1");

        // Batch When::Now (both layer-owned and block-backed), When::Reset, When::Start,
        // and an upscaler change alongside default TAA (None).
        let batch = [
            (sharpen_idx, sharpen_half),
            (lod_idx, lod_half),
            (shadow_idx, shadow_high),
            (res_idx, res_1080p),
            (upscaler_idx, upscaler_fsr),
            (taa_idx, None),
        ];

        QUEUED.store(false, std::sync::atomic::Ordering::Release);
        super::super::reset_save_count();
        let changed = change_many(&mut s_batch, &batch);
        assert_eq!(changed, 5);
        assert_eq!(super::super::save_count(), 1);
        assert!(QUEUED.load(std::sync::atomic::Ordering::Acquire));

        assert_eq!(s_batch.opts[sharpen_idx].wanted, sharpen_half);
        assert_eq!(s_batch.opts[sharpen_idx].running, sharpen_half);
        assert_eq!(s_batch.opts[sharpen_idx].queued, None);
        assert!((larp_gpu::sharpen::strength() - 0.5).abs() < 1e-6);

        assert_eq!(s_batch.opts[lod_idx].wanted, lod_half);
        assert_eq!(s_batch.opts[lod_idx].running, None);
        assert_eq!(s_batch.opts[lod_idx].queued, Some(lod_half));

        assert_eq!(s_batch.opts[shadow_idx].wanted, shadow_high);
        assert_eq!(s_batch.opts[shadow_idx].running, None);
        assert_eq!(s_batch.opts[shadow_idx].queued, Some(shadow_high));

        assert_eq!(s_batch.opts[res_idx].wanted, res_1080p);
        assert_eq!(s_batch.opts[res_idx].running, None);
        assert_eq!(s_batch.opts[res_idx].queued, None);

        assert_eq!(s_batch.opts[upscaler_idx].wanted, upscaler_fsr);
        assert_eq!(s_batch.opts[taa_idx].wanted, None);
        assert_eq!(s_batch.opts[taa_idx].running, None);
        assert_eq!(s_batch.opts[taa_idx].queued, None);

        QUEUED.store(false, std::sync::atomic::Ordering::Release);
        larp_gpu::sharpen::ask(0.0);
        super::super::reset_save_count();
        for &(idx, pick) in &batch {
            change(&mut s_single, idx, pick);
        }
        assert_eq!(super::super::save_count(), 5);
        assert!(QUEUED.load(std::sync::atomic::Ordering::Acquire));
        assert!((larp_gpu::sharpen::strength() - 0.5).abs() < 1e-6);

        for (batch_opt, single_opt) in s_batch.opts.iter().zip(s_single.opts.iter()) {
            assert_eq!(
                batch_opt.wanted, single_opt.wanted,
                "wanted mismatch for {}",
                batch_opt.def.key
            );
            assert_eq!(
                batch_opt.running, single_opt.running,
                "running mismatch for {}",
                batch_opt.def.key
            );
            assert_eq!(
                batch_opt.queued, single_opt.queued,
                "queued mismatch for {}",
                batch_opt.def.key
            );
        }
        assert_eq!(
            std::fs::read_to_string(&s_batch.path).unwrap(),
            std::fs::read_to_string(&s_single.path).unwrap()
        );

        // Verify an explicit TAA override in the same batch matches sequential change() semantics.
        let override_batch = [(upscaler_idx, upscaler_dlss), (taa_idx, taa_on)];
        super::super::reset_save_count();
        assert_eq!(change_many(&mut s_batch, &override_batch), 2);
        assert_eq!(super::super::save_count(), 1);
        for &(idx, pick) in &override_batch {
            change(&mut s_single, idx, pick);
        }
        assert_eq!(s_batch.opts[taa_idx].wanted, taa_on);
        assert_eq!(s_batch.opts[taa_idx].queued, Some(taa_on));
        assert_eq!(s_batch.opts[taa_idx].wanted, s_single.opts[taa_idx].wanted);
        assert_eq!(s_batch.opts[taa_idx].running, s_single.opts[taa_idx].running);
        assert_eq!(s_batch.opts[taa_idx].queued, s_single.opts[taa_idx].queued);
        assert_eq!(
            std::fs::read_to_string(&s_batch.path).unwrap(),
            std::fs::read_to_string(&s_single.path).unwrap()
        );

        QUEUED.store(false, std::sync::atomic::Ordering::Release);
        larp_gpu::sharpen::ask(0.0);
        larp_gpu::dlss::ask_upscaler(None);
        std::fs::remove_dir_all(&dir_batch).unwrap();
        std::fs::remove_dir_all(&dir_single).unwrap();
    }

    #[test]
    fn classic_untested_page_follows_untested_order() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("larp-menu-untested-order-{}-{stamp}", std::process::id()));
        let s = test_state(&dir);

        let list = on_page(&s, TAB_UNTESTED);
        let orders: Vec<usize> = list
            .iter()
            .map(|&i| super::super::look::untested_order(s.opts[i].def.key))
            .collect();
        assert!(orders.windows(2).all(|w| w[0] < w[1]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[test]
    fn keys_still_down_after_the_dialog_keep_the_menu_waiting() {
        let t0 = Instant::now();
        let until = t0 + DIALOG_RELEASE;
        // Enter still down: the wait starts over from now.
        let later = t0 + DIALOG_RELEASE * 2;
        assert_eq!(release_step(until, later, true), Some(later + DIALOG_RELEASE));
        // Nothing down but the time is not up (focus may not be back yet).
        assert_eq!(release_step(until, t0 + Duration::from_millis(10), false), Some(until));
        // Up for the whole time: over.
        assert_eq!(release_step(until, until, false), None);
        // Bounded variant stops extending once SWALLOW_MAX elapses even if a key stays stuck.
        assert_eq!(
            release_step_bounded(t0, until, t0 + SWALLOW_MAX - Duration::from_millis(50), true),
            Some(t0 + SWALLOW_MAX)
        );
        assert_eq!(release_step_bounded(t0, until, t0 + SWALLOW_MAX, true), None);
    }
}

#[cfg(test)]
mod swallow_tests {
    use super::*;

    #[test]
    fn post_close_step_clears_swallow_on_release_and_reports_expiry_when_stuck() {
        let t0 = Instant::now();
        let mut sw = Some(Swallow::start(TOGGLE, 0x3, &[0x79], t0));
        // Held immediately after close: blocks title and keeps swallow armed.
        assert_eq!(post_close_step(&mut sw, TOGGLE, 0x3, &[0x79], t0 + Duration::from_millis(50)), (true, false));
        assert!(sw.is_some());
        // Released cleanly: unblocks title, clears swallow, no expiry warning.
        assert_eq!(post_close_step(&mut sw, 0, 0, &[], t0 + Duration::from_millis(80)), (false, false));
        assert!(sw.is_none());
        // Subsequent polls with no swallow stay unblocked.
        assert_eq!(post_close_step(&mut sw, 0, 0, &[b'W'], t0 + Duration::from_millis(100)), (false, false));

        // Stuck key hitting SWALLOW_MAX: unblocks title, clears swallow, signals expiry.
        let mut stuck = Some(Swallow::start(TOGGLE, 0, &[0x79], t0));
        assert_eq!(post_close_step(&mut stuck, TOGGLE, 0, &[0x79], t0 + SWALLOW_MAX), (false, true));
        assert!(stuck.is_none());
    }

    #[test]
    fn closing_swallow_ignores_unrelated_keys_and_analog_drift() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(20);
        // Closed via Esc (0x1B) or gamepad B (bit 0x8):
        let sw = Swallow::start(BACK, 0x8, &[0x1B], t0);
        assert!(sw.active(BACK, 0x8, &[0x1B], t1));
        assert!(sw.active(0, 0x8, &[], t1));
        assert!(sw.active(0, 0, &[0x1B], t1));
        // Once closing inputs are released, unrelated movement keys, other
        // buttons, or analog stick drift (which does not set pad_buttons)
        // must not keep input blocked (#1254).
        assert!(!sw.active(0, 0, &[b'W'], t1));
        assert!(!sw.active(0, 0x4, &[], t1));
        assert!(!sw.active(0, 0, &[], t1));
    }

    #[test]
    fn closing_swallow_holds_controller_chord_until_both_buttons_release() {
        const VIEW: u32 = 0x2;
        const MENU: u32 = 0x1;
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(20);
        let sw = Swallow::start(TOGGLE, VIEW | MENU, &[], t0);
        // Releasing View while Menu is still held keeps swallowing Menu so Pause does not leak.
        assert!(sw.active(0, MENU, &[], t1));
        // Once both buttons release, input resumes immediately.
        assert!(!sw.active(0, 0, &[], t1));
    }

    #[test]
    fn closing_swallow_keeps_slow_one_second_chord_swallowed_until_release_or_cap() {
        const VIEW: u32 = 0x2;
        const MENU: u32 = 0x1;
        let t0 = Instant::now();
        let sw = Swallow::start(TOGGLE, VIEW | MENU, &[], t0);
        let at_1s = t0 + Duration::from_secs(1);
        // Holding View+Menu for ~1 s (or releasing Menu first while View is
        // still held) must remain swallowed so View does not leak and open the
        // world map right after closing F10.
        assert!(sw.active(TOGGLE, VIEW | MENU, &[], at_1s));
        assert!(sw.active(0, VIEW, &[], at_1s));
        // Releasing the chord resumes title input immediately.
        assert!(!sw.active(0, 0, &[], at_1s + Duration::from_millis(50)));
        // If the chord stays held through the 2 s safety cap, input resumes at the cap.
        assert!(!sw.active(TOGGLE, VIEW | MENU, &[], t0 + SWALLOW_MAX));
    }

    #[test]
    fn closing_swallow_expires_at_deadline_even_if_key_stays_stuck() {
        let t0 = Instant::now();
        let sw = Swallow::start(TOGGLE, 0, &[0x79], t0);
        assert!(sw.active(TOGGLE, 0, &[0x79], t0 + Duration::from_secs(1)));
        assert!(!sw.active(TOGGLE, 0, &[0x79], t0 + SWALLOW_MAX));
    }
}

#[cfg(test)]
mod dialog_cap_tests {
    use super::*;

    static STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn install(menu: Menu) {
        *super::super::state() = Some(super::super::State {
            path: std::path::PathBuf::new(),
            file: super::super::file::File::parse(""),
            opts: vec![],
            menu,
            manager: None,
            live: false,
            applied: false,
        });
    }

    fn take_state() -> super::super::State {
        let s = super::super::state().take().expect("the installed state");
        if s.menu.open {
            super::super::set_menu_open(false);
        }
        s
    }

    /// The wait after the dialog ends at its cap while a key is still down:
    /// that key was never released, so the polls after it must not read it as
    /// a new press.
    #[test]
    fn a_key_still_held_when_the_dialog_wait_hits_its_cap_does_not_fire() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (action, vks) in [(TOGGLE, &[0x79u8][..]), (CONFIRM, &[0x0Du8][..])] {
            let mut menu = Menu::default();
            let now = Instant::now();
            let started = now - SWALLOW_MAX - Duration::from_millis(1);
            menu.dialog_release = Some((started, now));
            menu.held = action;
            install(menu);
            // Past the cap on the first poll, the key down through both.
            input_with_state(action, 0, vks);
            input_with_state(action, 0, vks);
            let s = take_state();
            assert_eq!(s.menu.held, action, "a held key was forgotten");
            assert!(!s.menu.open, "a held key opened the menu: {action:#x}");
            assert!(s.menu.dialog_release.is_none());
        }
    }

    #[test]
    fn classic_tab_columns_are_ordered_and_fit_within_panel() {
        let cols = classic_tab_columns();
        assert_eq!(cols.len(), PAGE_COUNT);
        for i in 0..PAGE_COUNT {
            assert!(cols[i].0 < cols[i].1);
            assert!(cols[i].1 <= COLUMNS);
            if i + 1 < PAGE_COUNT {
                assert!(cols[i].1 <= cols[i + 1].0);
            }
        }
    }

    #[test]
    fn right_click_closes_open_menu_and_clears_queue() {
        let _guard = STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut menu = Menu::default();
        menu.open = true;
        install(menu);
        super::super::set_menu_open(true);
        clear_mouse_queue();
        on_mouse_right_click();
        assert!(input_with_state(0, 0, &[]));
        let s = take_state();
        assert!(!s.menu.open, "right click should close the F10 menu");
    }
}

#[cfg(test)]
mod controls_mode_tests {
    use super::*;

    #[test]
    fn classic_controls_tab_switches_input_mode_live_and_marks_tags() {
        let _guard = mouse::lock_controls_mode_for_test();
        if super::super::extra::start("controls").is_some_and(super::super::extra::fixed) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("larp-menu-controls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let mut s = State {
            path: dir.join("settings.ini"),
            file: super::super::file::File::parse(&super::super::file::default_text()),
            opts: Vec::new(),
            menu: Default::default(),
            manager: None,
            live: false,
            applied: false,
        };

        assert_eq!(control_choice_count(ControlRow::InputMode), 3);
        assert_eq!(control_choice_count(ControlRow::ButtonIcons), 4);
        assert_eq!(control_row_info(&s, ControlRow::InputMode).2, "now");
        assert_eq!(control_row_info(&s, ControlRow::ButtonIcons).2, "restart");

        apply_control_edit(&mut s, ControlRow::InputMode, 2);
        assert_eq!(mouse::controls_mode(), mouse::ControlsMode::Pad);
        assert_eq!(control_row_info(&s, ControlRow::Enabled).2, "pad");
        assert!(s.menu.note.as_deref().is_some_and(|n| n.contains("live; button icons update on restart")));

        let enabled_idx = control_rows()
            .iter()
            .position(|r| matches!(r, ControlRow::Enabled))
            .expect("Enabled row");
        s.menu.cursor[TAB_CONTROLS] = enabled_idx;
        act_on_controls(&mut s, CONFIRM);
        assert_eq!(
            s.menu.note.as_deref(),
            Some("Disabled while Input mode is Gamepad. Change Input mode above to Auto or Mouse & keyboard.")
        );

        apply_control_edit(&mut s, ControlRow::InputMode, 1);
        assert_eq!(mouse::controls_mode(), mouse::ControlsMode::Mnk);
        assert_eq!(control_row_info(&s, ControlRow::Enabled).2, "now");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
