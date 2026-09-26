//! Native Wayland window: one undecorated `xdg_toplevel` backed by a `wl_shm` software
//! buffer that receives a rendered `Framebuffer`. Target is GNOME 50 / Mutter, no toolkit.
//!
//! The Wayland plumbing (registry, shm slot pool, xdg window) is handled by
//! smithay-client-toolkit; we still own every pixel by blitting our own `Framebuffer`
//! into the shm buffer. This layer needs a live compositor, so it is verified by running
//! on Ubuntu 26.04 rather than by unit tests.

mod panes;

use std::error::Error;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use smithay_client_toolkit::reexports::calloop::{
    timer::{TimeoutAction, Timer},
    EventLoop, LoopHandle, PostAction,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    data_device_manager::{
        data_device::{DataDevice, DataDeviceData, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::DataSourceHandler,
        DataDeviceManagerState, WritePipe,
    },
    delegate_compositor, delegate_data_device, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_subcompositor, delegate_xdg_shell,
    delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{
            CursorIcon, PointerData, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec,
            ThemedPointer, BTN_LEFT, BTN_RIGHT,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell, XdgSurface,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
    subcompositor::SubcompositorState,
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::DndAction,
        wl_data_source::WlDataSource, wl_output, wl_pointer, wl_seat, wl_shm, wl_subsurface,
        wl_surface,
    },
    Connection, Proxy, QueueHandle,
};
use xubamp_render::vis::{AnalyzerStyle, BandWidth, OscStyle, VisMode, FFT_N};
use xubamp_render::{
    adwaita, compose_main_window, equalizer, fileinfo, hit, jump, marquee, menu, pledit,
    preferences, Framebuffer,
};
use xubamp_skin::{default_skin, Skin};

// Keyboard shortcuts are gated behind the `keyboard` feature so the host build stays free of the
// libxkbcommon build dependency (see Cargo.toml). These imports exist only when it is enabled.
#[cfg(feature = "keyboard")]
use smithay_client_toolkit::delegate_keyboard;
#[cfg(feature = "keyboard")]
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers};
#[cfg(feature = "keyboard")]
use wayland_client::protocol::wl_keyboard;

/// How often the marquee steps while a title is scrolling. Between scrolls the redraw timer
/// falls back to a once-a-second cadence for the clock, so an idle window stays cheap.
const MARQUEE_TICK: Duration = Duration::from_millis(100);

/// The paused clock blink beat: the pause glyph and time digits hide and show on this cadence,
/// the classic Winamp paused blink.
const BLINK_TICK: Duration = Duration::from_millis(600);

/// How long a marquee notice (e.g. the always-on-top explanation) stays before the title returns.
const NOTICE_DURATION: Duration = Duration::from_secs(2);

/// The visualizer's animation period while playing: the redraw timer steps and repaints it at
/// the user's refresh-rate setting, on the classic scale (10 fps up to the original's ~70 fps).
fn frame_fallback(refresh_rate: u8) -> Duration {
    Duration::from_millis(xubamp_render::vis::refresh_period_ms(refresh_rate))
}

/// Redraw cadence while the visualizer settles to baseline after a Stop (~30 fps): a few frames of
/// smooth decay, then it goes quiet.
const VIS_SETTLE_TICK: Duration = Duration::from_millis(33);

/// Two playlist clicks on the same row within this window count as a double-click, which plays it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Tracks scrolled per mouse-wheel notch over the playlist list.
const WHEEL_TRACKS_PER_NOTCH: f32 = 3.0;

/// Fills a caller-owned buffer with the most recent output samples (mono, oldest first) for the
/// visualizer to read each frame.
type SampleSource = Box<dyn FnMut(&mut [f32])>;

/// Returns the playlist rows plus the index and stable id of the currently-playing track, polled
/// each tick so the playlist window follows track changes. The window layer keeps selection/scroll
/// itself.
type PlaylistSource = Box<dyn FnMut() -> pledit::PlaylistView>;

/// Applies equalizer-specific controls to the player/configuration owner.
type EqualizerSink = Box<dyn FnMut(equalizer::Command)>;

/// A popup-menu request whose side effect belongs to the application layer. Saving an equalizer
/// preset carries the current live curve because the window layer owns slider interaction state.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuRequest {
    Action(menu::ClassicMenuAction),
    /// Main/playlist Eject and Play-on-empty use the file chooser's replace-and-play behavior.
    OpenMedia,
    SaveEqualizer(equalizer::Preset),
    /// Playlist editor mutations that need the player. The window layer attaches the selection (as
    /// display-row indices) or the sort key; the application layer maps them to the player.
    Playlist(PlaylistRequest),
    /// Scan the Audio Library roots (captured at the moment of the action, with the recurse
    /// preference) and append the audio files found to the playlist.
    AddLibrary { roots: Vec<PathBuf>, recurse: bool },
}

/// A playlist-editor operation to carry out on the player, emitted by the REM/SEL/MISC/LIST clusters
/// and the Del key. Selection is passed as display-row indices captured at the moment of the action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaylistRequest {
    RemoveSelected(Vec<usize>),
    Crop(Vec<usize>),
    RemoveAll,
    RemoveDead,
    Sort(PlaylistSort),
    Reverse,
    Randomize,
    Save,
    Load,
    /// Permute the whole playlist after a drag-to-reorder step: element `i` is the display index
    /// (before the move) of the track now shown at row `i`.
    Reorder(Vec<usize>),
    /// Append files dropped onto the playlist pane, in the order the drag carried them. Already
    /// filtered to existing regular files; the application still applies its own audio-only guard.
    AddFiles(Vec<PathBuf>),
}

/// The reorderings the MISC > Sort List submenu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistSort {
    Title,
    Filename,
    Path,
}

type MenuSink = Box<dyn FnMut(MenuRequest)>;
type PreferencesSink = Box<dyn FnMut(preferences::Command)>;

/// Which track the file-info box should describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileInfoQuery {
    /// The currently loaded track.
    Current,
    /// A playlist row by index.
    Row(usize),
}

/// Fetches everything the file-info box shows for a query; `None` keeps the box closed (nothing
/// loaded, or a build without the audio feature).
type FileInfoSource = Box<dyn FnMut(FileInfoQuery) -> Option<fileinfo::FileInfoData>>;
/// Writes the edited tag and refreshes the application's caches; the `Err` string shows in the
/// dialog's status line.
type FileInfoSaveSink = Box<dyn FnMut(&fileinfo::SaveRequest) -> Result<(), String>>;

/// An event produced outside the Wayland thread and applied on the next event-loop tick.
#[derive(Clone, Debug, PartialEq)]
pub enum ExternalEvent {
    EqualizerPreset(equalizer::Preset),
    /// A fully decoded and fallback-completed skin produced off the Wayland event thread.
    SkinLoaded(Box<Skin>),
    /// The Preferences "Add Directory..." chooser picked an Audio Library root (already
    /// persisted by the application); refresh the open Preferences page.
    LibraryRootChosen(PathBuf),
}

/// Result of polling application work such as a desktop-portal dialog. `pending` keeps the poll
/// cadence responsive without waking the idle player continuously.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExternalPoll {
    pub events: Vec<ExternalEvent>,
    pub pending: bool,
}

type ExternalSource = Box<dyn FnMut() -> ExternalPoll>;

/// Event sinks and live data sources used by the Wayland event loop. Grouping these keeps the
/// window constructor stable as secondary panes gain controls.
pub struct Runtime {
    on_command: Box<dyn FnMut(hit::Command)>,
    on_equalizer: EqualizerSink,
    on_menu: MenuSink,
    equalizer_presets: Vec<equalizer::Preset>,
    playback_source: Box<dyn FnMut() -> hit::Playback>,
    sample_source: SampleSource,
    playlist_source: PlaylistSource,
    external_source: ExternalSource,
    ui_options: UiOptions,
    preferences_model: preferences::PreferencesModel,
    on_preferences: PreferencesSink,
    file_info_source: FileInfoSource,
    on_file_info_save: FileInfoSaveSink,
}

impl Runtime {
    pub fn new(
        on_command: impl FnMut(hit::Command) + 'static,
        on_equalizer: impl FnMut(equalizer::Command) + 'static,
        on_menu: impl FnMut(MenuRequest) + 'static,
        equalizer_presets: Vec<equalizer::Preset>,
        playback_source: impl FnMut() -> hit::Playback + 'static,
        sample_source: impl FnMut(&mut [f32]) + 'static,
        playlist_source: impl FnMut() -> pledit::PlaylistView + 'static,
    ) -> Self {
        Self {
            on_command: Box::new(on_command),
            on_equalizer: Box::new(on_equalizer),
            on_menu: Box::new(on_menu),
            equalizer_presets,
            playback_source: Box::new(playback_source),
            sample_source: Box::new(sample_source),
            playlist_source: Box::new(playlist_source),
            external_source: Box::new(ExternalPoll::default),
            ui_options: UiOptions::default(),
            preferences_model: preferences::PreferencesModel::default(),
            on_preferences: Box::new(|_| {}),
            file_info_source: Box::new(|_| None),
            on_file_info_save: Box::new(|_| Err("tag editing is unavailable".to_owned())),
        }
    }

    /// Poll application-owned worker results on the Wayland thread. The source must never block.
    pub fn with_external_source(mut self, source: impl FnMut() -> ExternalPoll + 'static) -> Self {
        self.external_source = Box::new(source);
        self
    }

    /// Restore user-facing display choices before the first frame is composed.
    pub fn with_ui_options(mut self, options: UiOptions) -> Self {
        self.ui_options = options;
        self
    }

    /// Supply the persisted Preferences model and receive every committed setting command.
    pub fn with_preferences(
        mut self,
        model: preferences::PreferencesModel,
        sink: impl FnMut(preferences::Command) + 'static,
    ) -> Self {
        self.preferences_model = model;
        self.on_preferences = Box::new(sink);
        self
    }

    /// Supply the file-info box's data source and tag-save sink.
    pub fn with_file_info(
        mut self,
        source: impl FnMut(FileInfoQuery) -> Option<fileinfo::FileInfoData> + 'static,
        save: impl FnMut(&fileinfo::SaveRequest) -> Result<(), String> + 'static,
    ) -> Self {
        self.file_info_source = Box::new(source);
        self.on_file_info_save = Box::new(save);
        self
    }
}

/// Display choices owned by the window layer and persisted by the application after the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiOptions {
    pub time_display: hit::TimeDisplay,
    pub scroll_title: bool,
    /// Classic double-size mode: the main window (and the linked equalizer) render at 2x.
    pub double_size: bool,
    /// Whether the clutterbar column shows (off draws the blank strip).
    pub show_clutterbar: bool,
    /// Edge-snap threshold for pane drags, in pixels (0 disables).
    pub snap_px: u8,
    pub visualization_mode: VisMode,
    pub visualization_show_peaks: bool,
    pub analyzer_style: AnalyzerStyle,
    pub band_width: BandWidth,
    pub oscilloscope_style: OscStyle,
    pub bar_falloff: u8,
    pub peak_falloff: u8,
    pub refresh_rate: u8,
    /// Whether the desktop prefers a dark color scheme, so the native (non-skin) menus and dialogs
    /// use the Adwaita dark palette. Read from the settings portal by the application at startup.
    pub dark: bool,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            time_display: hit::TimeDisplay::Elapsed,
            scroll_title: true,
            double_size: false,
            show_clutterbar: true,
            snap_px: 15,
            visualization_mode: VisMode::Bars,
            visualization_show_peaks: true,
            analyzer_style: AnalyzerStyle::Normal,
            band_width: BandWidth::Thick,
            oscilloscope_style: OscStyle::Lines,
            bar_falloff: 3,
            peak_falloff: 3,
            refresh_rate: 8,
            dark: false,
        }
    }
}

/// Persistable pane layout restored before the first mapped frame. Positions are relative to the
/// main surface; playlist size is its remembered expanded size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneLayout {
    pub main_shaded: bool,
    pub equalizer_open: bool,
    pub equalizer_position: (i32, i32),
    pub playlist_open: bool,
    pub playlist_shaded: bool,
    pub playlist_position: (i32, i32),
    pub playlist_size: (u32, u32),
}

/// User-visible UI state returned after the main window closes. Transient interaction fields such
/// as hovered buttons and active pointer drags are deliberately excluded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionState {
    pub panes: PaneLayout,
    pub equalizer_enabled: bool,
    pub equalizer_shaded: bool,
    pub equalizer_preamp_db: f32,
    pub equalizer_bands_db: [f32; 10],
    pub time_display: hit::TimeDisplay,
    pub scroll_title: bool,
    pub double_size: bool,
    pub visualization_mode: VisMode,
    pub visualization_show_peaks: bool,
    pub analyzer_style: AnalyzerStyle,
    pub band_width: BandWidth,
    pub oscilloscope_style: OscStyle,
    pub bar_falloff: u8,
    pub peak_falloff: u8,
    pub refresh_rate: u8,
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self {
            main_shaded: false,
            equalizer_open: false,
            equalizer_position: (0, xubamp_skin::sprites::MAIN_H),
            playlist_open: false,
            playlist_shaded: false,
            playlist_position: (xubamp_skin::sprites::MAIN_W, 0),
            playlist_size: (
                xubamp_skin::sprites::PLEDIT_W as u32,
                xubamp_skin::sprites::PLEDIT_H as u32,
            ),
        }
    }
}

/// Upload an RGBA framebuffer into a surface's shm pool (upscaled by `scale` for double-size)
/// and commit. The shared present path for every pane and dialog.
fn present_frame(
    pool: &mut SlotPool,
    fb: &Framebuffer,
    surface: &wl_surface::WlSurface,
    scale: u32,
    what: &str,
) {
    let (w, h) = (fb.width * scale, fb.height * scale);
    let stride = w as i32 * 4;
    let (buffer, canvas) = pool
        .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        .unwrap_or_else(|error| panic!("create {what} wl_shm buffer: {error:?}"));
    xubamp_render::write_bgra_scaled(fb, scale, canvas);
    surface.damage_buffer(0, 0, w as i32, h as i32);
    buffer
        .attach_to(surface)
        .unwrap_or_else(|error| panic!("attach {what} buffer: {error:?}"));
    surface.commit();
}

#[derive(Clone, Copy, Debug)]
struct PaneDrag {
    /// Pointer position in parent-surface coordinates when the press began.
    press: panes::Point,
    /// Pane position when the press began.
    origin: panes::Point,
    moved: bool,
}

/// Largest movement accepted from one pointer sample, in parent-surface pixels.
/// A grab re-delivered in the wrong coordinate space jumps by thousands of pixels.
/// A real sample stays well under this.
const MAX_PANE_DRAG_STEP: i32 = 1024;

fn pane_drag_step_ok(dx: i32, dy: i32) -> bool {
    dx.abs() <= MAX_PANE_DRAG_STEP && dy.abs() <= MAX_PANE_DRAG_STEP
}

#[derive(Clone, Copy, Debug)]
struct PaneResize {
    /// Pointer position in parent-surface coordinates when the press began.
    press: panes::Point,
    width: i32,
    height: i32,
}

/// The playlist is a child surface of the main `xdg_toplevel`, not another toplevel. Wayland lets a
/// client position subsurfaces, so this preserves classic edge snapping and makes the panes travel
/// together when Mutter moves the main window. Content and selection live in `App::playlist_state`,
/// so close/reopen loses nothing.
struct PlaylistWin {
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    pool: SlotPool,
    fb: Framebuffer,
    /// Position relative to the main surface. Subsurfaces may extend outside their parent and keep
    /// receiving pointer input there.
    position: panes::Point,
    /// Current pane size in px (at least the classic minimum).
    width: i32,
    height: i32,
    drag: Option<PaneDrag>,
    /// Pane position at the left-button press, so a close click can undo a bogus drag.
    gesture_origin: Option<panes::Point>,
    resize: Option<PaneResize>,
    /// The last bare title-bar click, for double-click windowshade toggling. Button clicks and moves
    /// do not participate.
    title_last_click: Option<Instant>,
    /// A detected title-bar double-click waiting for its release; the toggle is deferred to the
    /// release so a quick click-then-drag still drags.
    shade_on_release: bool,
    /// Whether the pointer is currently over the bottom-right resize grip, so the resize cursor is
    /// set only on the hover transition rather than on every motion event.
    grip_hover: bool,
    /// Whether a scrollbar-thumb drag is in progress, so motion maps the pointer to the scroll
    /// position until the button is released.
    scrollbar_drag: bool,
    /// An in-progress row drag (Winamp's drag-to-reorder), armed by a press on a track row.
    row_drag: Option<RowDrag>,
}

/// A playlist row drag: every whole row of pointer travel from the press moves the selected
/// tracks by one position (Webamp's `dragSelected` stepping over its `TRACK_HEIGHT`).
#[derive(Debug, Clone, Copy)]
struct RowDrag {
    /// The window-local y of the press that started the drag.
    press_y: i32,
    /// Whole rows of travel already accounted for, so each motion applies only the new delta.
    /// Follows the pointer even across clamped (impossible) moves, so reversing direction
    /// responds immediately, like Webamp.
    applied: i32,
}

/// Equalizer child-surface resources. The renderer owns all control state; this wrapper only owns
/// Wayland presentation and title-bar dragging.
struct EqualizerWin {
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    pool: SlotPool,
    fb: Framebuffer,
    position: panes::Point,
    drag: Option<PaneDrag>,
    /// Pane position at the left-button press, so a close click can undo a bogus drag.
    gesture_origin: Option<panes::Point>,
    title_last_click: Option<Instant>,
    /// A detected title-bar double-click waiting for its release; the toggle is deferred to the
    /// release so a quick click-then-drag still drags.
    shade_on_release: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupOwner {
    Main,
    EqualizerPresets,
    PlaylistMenu(pledit::BottomButton),
}

struct PopupMenuWin {
    owner: PopupOwner,
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    pool: SlotPool,
    fb: Framebuffer,
    model: menu::Menu<menu::ClassicMenuAction>,
    interaction: menu::MenuInteraction,
}

/// The "Jump to file" dialog window (classic `J`): a standalone toplevel that filters the track
/// list and plays the pick, without touching the playlist. Its content lives in `App::jump_state`.
struct JumpWin {
    window: Window,
    pool: SlotPool,
    fb: Framebuffer,
    configured: bool,
    width: i32,
    height: i32,
    /// A title-bar press deferred into a compositor move.
    armed_move: Option<(i32, i32, u32)>,
    /// The last result row clicked and when, to detect a double-click (which plays it).
    last_click: Option<(usize, Instant)>,
}

/// The classic file-info box as a native-style toplevel. The pure renderer owns the form and
/// editing; this wrapper owns only the Wayland toplevel and shm presentation resources.
struct FileInfoWin {
    window: Window,
    pool: SlotPool,
    fb: Framebuffer,
    configured: bool,
    armed_move: Option<(i32, i32, u32)>,
}

impl FileInfoWin {
    fn present(&mut self) {
        present_frame(&mut self.pool, &self.fb, self.window.wl_surface(), 1, "file-info");
    }
}

/// Native OS-style Preferences window. The pure renderer owns its controls and accessibility
/// metadata; this wrapper owns only the Wayland toplevel and shm presentation resources.
struct PreferencesWin {
    window: Window,
    pool: SlotPool,
    fb: Framebuffer,
    configured: bool,
    width: i32,
    height: i32,
    armed_move: Option<(i32, i32, u32)>,
}

impl PreferencesWin {
    fn present(&mut self) {
        present_frame(&mut self.pool, &self.fb, self.window.wl_surface(), 1, "preferences");
    }
}

impl JumpWin {
    fn present(&mut self) {
        present_frame(&mut self.pool, &self.fb, self.window.wl_surface(), 1, "jump");
    }
}

/// Snap a requested playlist dimension to the classic resize grid: the minimum plus a whole
/// number of segments, rounding to the nearest segment like Winamp's drag (Webamp's
/// `Math.round(delta / segment)`), never below the minimum.
/// Resolve the playlist typeface the skin names in `pledit.txt` through fontconfig, with the
/// system UI font behind it so lowercase titles still render when fontconfig is missing. `None`
/// only when neither is available.
fn resolve_pl_font(skin: &Skin) -> Option<adwaita::UiFont> {
    let name = skin
        .pledit_colors
        .as_ref()
        .map_or("Arial", |c| c.font.as_str());
    adwaita::UiFont::load_named(name).or_else(adwaita::UiFont::load_system)
}

fn snap_playlist_dimension(requested: i32, base: i32, segment: i32) -> i32 {
    let delta = (requested - base).max(0);
    base + (delta + segment / 2) / segment * segment
}

/// Explain a failed Wayland connection in terms of what the user can do about it.
///
/// xubamp draws by writing pixels into `wl_shm` buffers and talking xdg-shell directly: there is no
/// toolkit underneath and no X11 code path, so on an X11 login session there is nothing to fall
/// back to. XWayland does not help either, since it runs X11 clients on Wayland, not the reverse.
/// The bare "could not find wayland compositor" leaves that entirely unsaid.
fn no_compositor(error: &str) -> String {
    // Empty counts as unset: launchers and containers routinely pass `WAYLAND_DISPLAY=` to mean
    // "no Wayland here", and reading that as a configured display gives exactly the wrong advice.
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    session_hint(error, set("WAYLAND_DISPLAY"), set("DISPLAY"))
}

/// The wording of [`no_compositor`], with the session detection passed in so every branch is
/// testable.
fn session_hint(error: &str, wayland: bool, x11: bool) -> String {
    match (wayland, x11) {
        (false, true) => format!(
            "{error}. DISPLAY is set and WAYLAND_DISPLAY is not, so this is an X11 session. \
             xubamp is a native Wayland client with no X11 backend: choose a Wayland session at \
             the login screen, or run it inside a nested compositor \
             (`weston --backend=x11` and start xubamp from its terminal)"
        ),
        (false, false) => format!(
            "{error}. WAYLAND_DISPLAY is not set: xubamp needs a graphical Wayland session, not a \
             plain terminal or an SSH login"
        ),
        _ => format!("{error}. WAYLAND_DISPLAY is set, so the compositor socket it names is \
             missing or refused the connection"),
    }
}

/// One of the three docked panes. They are separate Wayland surfaces (the main `xdg_toplevel` and
/// two `wl_subsurface` children) laid out in the parent's coordinate space, which is what lets a
/// pointer grab that started on one be routed to it from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Main,
    Equalizer,
    Playlist,
}

/// What [`App::route_pane_event`] does with one pointer event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaneRouting {
    /// The pane that handles the event.
    target: Pane,
    /// The left-button grab afterwards.
    grab: Option<Pane>,
    /// Whether a grab was still open when a new press arrived, meaning its release went missing
    /// and the drag it belongs to has to be abandoned before this press starts a new one.
    stale: bool,
}

/// The grab bookkeeping behind [`App::route_pane_event`], kept pure so the routing is testable
/// without a compositor. `grab` is the pane holding the left button, `pane` the one whose surface
/// the event actually arrived on.
fn route_grab(grab: Option<Pane>, pane: Pane, kind: &PointerEventKind) -> PaneRouting {
    match kind {
        PointerEventKind::Press { button, .. } if *button == BTN_LEFT => PaneRouting {
            target: pane,
            grab: Some(pane),
            stale: grab.is_some(),
        },
        PointerEventKind::Release { button, .. } if *button == BTN_LEFT => PaneRouting {
            target: grab.unwrap_or(pane),
            grab: None,
            stale: false,
        },
        PointerEventKind::Motion { .. } => PaneRouting {
            target: grab.unwrap_or(pane),
            grab,
            stale: false,
        },
        // Enter, Leave, and Axis stay with the surface that reported them: the panes use enter and
        // leave for cursor and hover feedback, and an axis event has no grab to belong to.
        _ => PaneRouting {
            target: pane,
            grab,
            stale: false,
        },
    }
}

/// Re-express a surface-local point from a pane at `origin` in the coordinates of a pane at
/// `target`, both origins being in the parent surface's space.
fn translate_pane_point(origin: panes::Point, target: panes::Point, x: i32, y: i32) -> (i32, i32) {
    (x + origin.x - target.x, y + origin.y - target.y)
}

/// The one drag-and-drop flavour the playlist accepts. Every file manager on the desktop offers it
/// (Nautilus, Dolphin, Thunar, Files-over-portal), and it is the only one that carries a list.
const URI_LIST_MIME: &str = "text/uri-list";

/// Cap on a dropped `text/uri-list` payload, so a misbehaving source cannot grow our buffer without
/// bound. A thousand paths fit in well under this.
const URI_LIST_MAX_BYTES: usize = 1 << 20;

/// Parse an RFC 2483 `text/uri-list` payload into local paths, keeping the drag's order. Blank
/// lines and `#` comments are skipped, and only `file:` URIs on this machine survive: a URL with
/// any other scheme, or a remote host, names nothing we can decode.
fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(file_uri_to_path)
        .collect()
}

/// Decode one `file://[host]/path` URI into a path. The host must be empty or `localhost`; the
/// path is percent-decoded byte-wise, because a Unix path is bytes and need not be UTF-8.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let rest = uri.strip_prefix("file://")?;
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(slash) if &rest[..slash] == "localhost" => &rest[slash..],
        _ => return None,
    };
    Some(PathBuf::from(OsString::from_vec(percent_decode(path)?)))
}

/// Percent-decode a URI path into raw bytes. `None` on a truncated or non-hex escape, so a
/// malformed URI is dropped rather than turned into a wrong path.
fn percent_decode(text: &str) -> Option<Vec<u8>> {
    let src = text.as_bytes();
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%' {
            let hex = std::str::from_utf8(src.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The droppable targets in a `text/uri-list` payload: existing regular files, in drag order.
/// Directories are deliberately skipped. Adding a folder means deciding whether to recurse and how
/// to sort what comes back, which is what the playlist's own ADD DIR does with the user's
/// preferences; a drop has no way to ask.
fn dropped_files(text: &str) -> Vec<PathBuf> {
    parse_uri_list(text)
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

/// Merge a polled playlist view into the window's list state, returning whether the window needs a
/// repaint. `followed` is the id of the track the view last scrolled to, updated in place.
///
/// The list scrolls to the playing row only when a DIFFERENT track started, keyed on the track's
/// stable id rather than its index. The index also moves when rows above the playing track are
/// removed or reordered, and yanking the list back to the playing song because the user deleted a
/// row above it is not following playback; the view stays where they left it.
fn apply_playlist_view(
    state: &mut pledit::PlState,
    followed: &mut Option<u64>,
    view: pledit::PlaylistView,
    window_h: i32,
) -> bool {
    if view.rows == state.rows && view.current == state.current && view.current_id == *followed {
        return false;
    }
    let started = view.current_id.is_some() && view.current_id != *followed;
    state.rows = view.rows;
    state.current = view.current;
    *followed = view.current_id;
    if started {
        if let Some(i) = view.current {
            state.scroll_to(i, window_h);
        }
    }
    true
}

/// Resolve a requested playlist size into the actual buffer size and the remembered expanded size.
/// While shaded, only width updates; restoring recovers the pre-shade height. Requested sizes snap
/// to the classic 25x29 resize segments from the 275x116 base, like the original's chunked resize;
/// a stored size passes through untouched so a restored session keeps its exact geometry.
fn playlist_configured_size(
    shaded: bool,
    expanded: (i32, i32),
    suggested: (Option<i32>, Option<i32>),
) -> ((i32, i32), (i32, i32)) {
    let mut expanded = (
        expanded.0.max(xubamp_skin::sprites::PLEDIT_W),
        expanded.1.max(xubamp_skin::sprites::PLEDIT_H),
    );
    if let Some(w) = suggested.0 {
        expanded.0 = snap_playlist_dimension(
            w,
            xubamp_skin::sprites::PLEDIT_W,
            xubamp_skin::sprites::PLEDIT_SEGMENT_W,
        );
    }
    if shaded {
        ((expanded.0, xubamp_skin::sprites::PLEDIT_SHADE_H), expanded)
    } else {
        if let Some(h) = suggested.1 {
            expanded.1 = snap_playlist_dimension(
                h,
                xubamp_skin::sprites::PLEDIT_H,
                xubamp_skin::sprites::PLEDIT_SEGMENT_H,
            );
        }
        (expanded, expanded)
    }
}

/// Open the main window for `skin` and run until the user closes it. `title` is the song title
/// shown in the marquee (empty for none). `on_command` is called on the event-loop thread for
/// every UI command: a transport button click, a volume/balance change as its slider is dragged,
/// or a seek when the position bar is released; the caller bridges it to the audio engine.
/// `playback_source` is polled each redraw tick for the clock snapshot (elapsed, seek-bar position,
/// duration, and whether audio is playing). `sample_source` fills a buffer with the most recent
/// output samples (mono, oldest first) for the visualizer, so this layer animates it without
/// knowing anything about audio.
pub fn run(
    skin: Skin,
    title: String,
    equalizer_state: equalizer::EqState,
    pane_layout: PaneLayout,
    runtime: Runtime,
) -> Result<SessionState, Box<dyn Error>> {
    let conn = Connection::connect_to_env().map_err(|error| no_compositor(&error.to_string()))?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh)?;
    let subcompositor =
        SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)?;
    let xdg_shell = XdgShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    // Drag-and-drop onto the playlist. Optional: a compositor without wl_data_device_manager just
    // means nothing can be dropped, which is not worth refusing to start over.
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();

    let mut visualization = xubamp_render::vis::VisState::default();
    visualization.mode = runtime.ui_options.visualization_mode;
    visualization.show_peaks = runtime.ui_options.visualization_show_peaks;
    visualization.analyzer_style = runtime.ui_options.analyzer_style;
    visualization.band_width = runtime.ui_options.band_width;
    visualization.osc_style = runtime.ui_options.oscilloscope_style;
    visualization.bar_falloff = runtime.ui_options.bar_falloff;
    visualization.peak_falloff = runtime.ui_options.peak_falloff;
    visualization.refresh_rate = runtime.ui_options.refresh_rate;
    let state = hit::UiState {
        title,
        shade: pane_layout.main_shaded,
        time_display: runtime.ui_options.time_display,
        scroll_title: runtime.ui_options.scroll_title,
        double_size: runtime.ui_options.double_size,
        show_clutterbar: runtime.ui_options.show_clutterbar,
        vis: visualization,
        ..Default::default()
    };
    panes::set_snap_px(i32::from(runtime.ui_options.snap_px));
    let fb = compose_main_window(&skin, &state);
    // Double-size renders the same skin-space frame into a 2x buffer, so the toplevel's size and
    // pool are the scaled dimensions while composition and hit-testing stay in skin space.
    let ui_scale: u32 = if runtime.ui_options.double_size { 2 } else { 1 };
    let (w, h) = (fb.width * ui_scale, fb.height * ui_scale);

    let surface = compositor.create_surface(&qh);
    // RequestClient: no server-side decorations. We draw the whole window ourselves.
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestClient, &qh);
    window.set_title("xubamp");
    window.set_app_id("xubamp");
    // Classic main window is a fixed size.
    window.set_min_size(Some((w, h)));
    window.set_max_size(Some((w, h)));
    // Child panes extend outside the root surface. Keep the xdg window geometry pinned to the main
    // pane so their bounding box does not change Mutter's placement or resize calculations.
    window.set_window_geometry(0, 0, w, h);
    window.commit();

    let pool = SlotPool::new(w as usize * h as usize * 4, &shm)?;

    // Build the calloop event loop before the App so its LoopHandle can be handed both to the
    // redraw timer and (with the `keyboard` feature) to the keyboard, on which SCTK schedules key
    // repeat. The timer is what makes the clock tick; the blocking dispatch we replaced could only
    // wake on Wayland events, never on its own.
    let mut event_loop: EventLoop<App> =
        EventLoop::try_new().expect("failed to create the calloop event loop");
    let loop_handle = event_loop.handle();

    // WaylandSource feeds compositor events into the loop and flushes our requests back out; it
    // takes the connection (cheap Arc clone) and the queue by value.
    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("failed to insert the Wayland source");

    let pl_font = resolve_pl_font(&skin);
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        compositor,
        subcompositor,
        xdg_shell,
        shm,
        pool,
        window,
        skin,
        state,
        fb,
        on_command: runtime.on_command,
        on_equalizer: runtime.on_equalizer,
        on_menu: runtime.on_menu,
        on_preferences: runtime.on_preferences,
        equalizer_presets: runtime.equalizer_presets,
        playback_source: runtime.playback_source,
        sample_source: runtime.sample_source,
        playlist: None,
        playlist_state: pledit::PlState {
            shade: pane_layout.playlist_shaded,
            ..Default::default()
        },
        playlist_current_id: None,
        pane_grab: None,
        active_pane: Pane::Main,
        data_device_manager,
        data_device: None,
        dnd_on_playlist: false,
        pl_size: (
            i32::try_from(pane_layout.playlist_size.0).unwrap_or(i32::MAX),
            i32::try_from(pane_layout.playlist_size.1).unwrap_or(i32::MAX),
        ),
        pl_position: panes::Point {
            x: pane_layout.playlist_position.0,
            y: pane_layout.playlist_position.1,
        },
        jump_win: None,
        jump_state: jump::JumpState::default(),
        preferences_win: None,
        preferences_state: preferences::PreferencesState::new(runtime.preferences_model),
        file_info_win: None,
        file_info_state: fileinfo::FileInfoState::default(),
        file_info_source: runtime.file_info_source,
        on_file_info_save: runtime.on_file_info_save,
        #[cfg(feature = "keyboard")]
        file_info_keyboard_focus: false,
        ui_font: adwaita::UiFont::load_system(),
        pl_font,
        ui_palette: if runtime.ui_options.dark {
            adwaita::Palette::dark()
        } else {
            adwaita::Palette::light()
        },
        playlist_source: runtime.playlist_source,
        external_source: runtime.external_source,
        mod_ctrl: false,
        mod_shift: false,
        last_click: None,
        title_last_click: None,
        main_shade_on_release: false,
        double_size: runtime.ui_options.double_size,
        vis_samples: vec![0.0; FFT_N],
        last_marquee: Instant::now(),
        last_blink: Instant::now(),
        notice_until: None,
        fps_frames: 0,
        fps_since: Instant::now(),
        qh: qh.clone(),
        playing: false,
        stopped: false,
        equalizer: None,
        equalizer_state,
        equalizer_position: panes::Point {
            x: pane_layout.equalizer_position.0,
            y: pane_layout.equalizer_position.1,
        },
        pending_equalizer_open: pane_layout.equalizer_open,
        pending_playlist_open: pane_layout.playlist_open,
        popup_menu: None,
        pointer: None,
        seat: None,
        armed_move: None,
        #[cfg(feature = "keyboard")]
        keyboard: None,
        #[cfg(feature = "keyboard")]
        keyboard_focus: false,
        #[cfg(feature = "keyboard")]
        preferences_keyboard_focus: false,
        #[cfg(feature = "keyboard")]
        modifiers: Modifiers::default(),
        loop_handle: loop_handle.clone(),
        configured: false,
        exit: false,
    };

    // A self-re-arming redraw timer. Each tick steps the marquee and polls the clock, then
    // reschedules itself: fast while a title is scrolling, once a second otherwise, so an idle
    // window barely wakes.
    loop_handle
        .insert_source(
            Timer::from_duration(MARQUEE_TICK),
            |_deadline, _meta, app: &mut App| TimeoutAction::ToDuration(app.tick()),
        )
        .expect("failed to insert the redraw timer");

    // `None` blocks until a Wayland event or the timer fires; no busy loop.
    while !app.exit {
        event_loop.dispatch(None, &mut app)?;
    }
    Ok(app.session_state())
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    /// The decoded skin, kept so the window can be recomposed when UI state changes.
    skin: Skin,
    /// Current interaction state (which button is held, etc.), drives composition.
    state: hit::UiState,
    /// The composited frame for the current `state`, uploaded to the shm buffer by `draw`.
    fb: Framebuffer,
    /// Sink for UI commands (transport clicks, slider drags, seek), called on the event-loop
    /// thread.
    on_command: Box<dyn FnMut(hit::Command)>,
    /// Sink for DSP-specific equalizer changes.
    on_equalizer: EqualizerSink,
    /// Sink for popup actions whose side effects live above the window layer (file choosers,
    /// settings, skin selection).
    on_menu: MenuSink,
    /// Sink for committed values from the native Preferences surface.
    on_preferences: PreferencesSink,
    /// Canonical DSP-provided preset values paired with the labels shown by the popup.
    equalizer_presets: Vec<equalizer::Preset>,
    /// Polled each redraw tick for the clock snapshot (elapsed, seek-bar position, duration,
    /// playing).
    playback_source: Box<dyn FnMut() -> hit::Playback>,
    /// Fills `vis_samples` with the most recent output samples for the visualizer, per tick.
    sample_source: SampleSource,
    /// Scratch buffer of recent samples the visualizer reads (reused each frame, no per-tick alloc).
    vis_samples: Vec<f32>,
    /// When the marquee last stepped, so it advances on its own ~100ms wall clock independent of
    /// how fast the visualizer drives the redraw timer.
    last_marquee: Instant,
    /// When the paused blink last toggled, so it beats on its own ~600ms wall clock.
    last_blink: Instant,
    /// When the current marquee notice expires and the title takes the strip back.
    notice_until: Option<Instant>,
    /// `XUBAMP_DEBUG_FPS` counters: animated frames since `fps_since`.
    fps_frames: u32,
    fps_since: Instant,
    /// The compositor, kept so a cursor surface can be created when the pointer is set up.
    compositor: CompositorState,
    /// Positions the playlist and equalizer as child panes of the main toplevel.
    subcompositor: SubcompositorState,
    /// The xdg shell, kept alive so standalone dialogs can be created on demand.
    xdg_shell: XdgShell,
    /// The pointer, once the seat reports the capability. A themed pointer so we can set a proper
    /// arrow cursor on enter (without it the window inherits whatever cursor was last active).
    /// `None` on a seat with no mouse.
    pointer: Option<ThemedPointer<PointerData>>,
    /// The seat the pointer belongs to, kept so a title-bar press can start an interactive
    /// move: `xdg_toplevel.move` needs the seat plus the press serial.
    seat: Option<wl_seat::WlSeat>,
    /// A title-bar press that has not yet become a window drag: the press position and its serial.
    /// The compositor move is deferred until the pointer moves past a small threshold, so a click
    /// (or a near-miss on a title-bar button) does not jump the window. Cleared on release/leave or
    /// once the move starts.
    armed_move: Option<(i32, i32, u32)>,
    /// The keyboard, once the seat reports the capability. Created with repeat so held seek/volume
    /// keys auto-ramp; `None` on a seat with no keyboard.
    #[cfg(feature = "keyboard")]
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Whether our surface currently holds keyboard focus, so a shortcut fires only while focused.
    #[cfg(feature = "keyboard")]
    keyboard_focus: bool,
    /// Whether the active keyboard surface is specifically Preferences rather than a player pane.
    #[cfg(feature = "keyboard")]
    preferences_keyboard_focus: bool,
    /// The latest modifier state. Key press events do not carry it, so it is cached here from
    /// `update_modifiers` and read to decide whether a shortcut's modifiers are clear.
    #[cfg(feature = "keyboard")]
    modifiers: Modifiers,
    /// A handle to the event loop: the keyboard is created on it with SCTK's calloop-driven key
    /// repeat, and a drop's transfer pipe is read on it too. The `'static` pins the loop's lifetime.
    loop_handle: LoopHandle<'static, App>,
    /// A queue handle, kept so child surfaces and dialogs can be created after startup.
    qh: QueueHandle<App>,
    /// Whether audio is playing, from the last playback poll. The visualizer only animates from
    /// live audio while this holds.
    playing: bool,
    /// Whether playback is stopped (vs paused), from the last poll. Stop settles the visualizer to
    /// baseline; a pause freezes it on its last frame.
    stopped: bool,
    /// Equalizer pane and its state, which survive close/reopen.
    equalizer: Option<EqualizerWin>,
    equalizer_state: equalizer::EqState,
    equalizer_position: panes::Point,
    /// Restored only after the root's initial xdg configure, when child surfaces may be mapped.
    pending_equalizer_open: bool,
    pending_playlist_open: bool,
    popup_menu: Option<PopupMenuWin>,
    /// The secondary playlist pane (PLEDIT), or `None` when closed.
    playlist: Option<PlaylistWin>,
    /// The playlist window's content + selection/scroll state; survives close/reopen.
    playlist_state: pledit::PlState,
    /// Stable id of the track the playlist view last followed. Compared against the polled id to
    /// tell a new track starting from the current one merely shifting index under a list edit.
    playlist_current_id: Option<u64>,
    /// Which docked pane took the current left-button press, so the rest of the drag and its
    /// release reach that pane whatever surface the compositor delivers them on. See
    /// [`App::route_pane_event`].
    pane_grab: Option<Pane>,
    /// The pane the user last clicked. The three panes are subsurfaces of one toplevel, so the
    /// compositor gives them a single keyboard focus; this is our own stand-in for which one the
    /// keys belong to, and it is what sends the arrow keys to the playlist instead of the volume.
    active_pane: Pane,
    /// Drag-and-drop plumbing: the manager global (absent on a compositor without it) and the
    /// seat's data device, kept alive for as long as the seat has a pointer.
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    /// Whether the drag currently hovering us is over the playlist pane and offers a URI list, so
    /// the drop is ours to take.
    dnd_on_playlist: bool,
    /// The playlist pane's last expanded size, remembered across shade and close/reopen.
    pl_size: (i32, i32),
    /// Last child-surface position, remembered across close/reopen.
    pl_position: panes::Point,
    /// The "Jump to file" dialog window, or `None` when closed.
    jump_win: Option<JumpWin>,
    /// The jump dialog's search query, track list, and result selection.
    jump_state: jump::JumpState,
    /// Singleton native Preferences window and its pure interaction model.
    preferences_win: Option<PreferencesWin>,
    preferences_state: preferences::PreferencesState,
    /// The classic file-info box (a native-style toplevel) and its pure form state.
    file_info_win: Option<FileInfoWin>,
    file_info_state: fileinfo::FileInfoState,
    /// Fetches the described track's facts and tags; a `None` keeps the box closed.
    file_info_source: FileInfoSource,
    /// Writes the edited ID3v1 tag and refreshes the application caches.
    on_file_info_save: FileInfoSaveSink,
    /// Whether the active keyboard surface is the file-info box.
    #[cfg(feature = "keyboard")]
    file_info_keyboard_focus: bool,
    /// System UI font (Adwaita Sans / Cantarell / DejaVu) loaded once, used to paint the non-skin
    /// menus and dialogs natively. `None` on a host with no usable font, where they fall back to the
    /// classic bitmap chrome.
    ui_font: Option<adwaita::UiFont>,
    /// The playlist rows' font: the face `pledit.txt` names, resolved through fontconfig (refreshed
    /// on every skin swap), with the system UI font behind it. `None` only when neither resolves,
    /// where the rows keep the uppercase 5x7 bitmap fallback.
    pl_font: Option<adwaita::UiFont>,
    /// The Adwaita palette (light or dark) chosen from the desktop color scheme at startup.
    ui_palette: adwaita::Palette,
    /// Latest Ctrl/Shift state, mirrored from `update_modifiers`. Always present (unlike the
    /// keyboard-gated `modifiers`) so the pointer handler can read them for ctrl/shift-click
    /// selection; they simply stay false in a build without the keyboard feature.
    mod_ctrl: bool,
    mod_shift: bool,
    /// The last playlist row clicked and when, to detect a double-click (which plays the row).
    last_click: Option<(usize, Instant)>,
    /// When the main title bar was last clicked, to detect a double-click (which toggles windowshade,
    /// like the classic title-bar double-click). Cleared once a click becomes a window drag.
    title_last_click: Option<Instant>,
    /// A detected title-bar double-click waiting for its release. The shade toggle is deferred to
    /// the release so a quick click-then-drag still drags (the motion cancels this instead of the
    /// press swallowing the drag).
    main_shade_on_release: bool,
    /// Classic double-size mode: the main window and the equalizer render at 2x (nearest
    /// neighbour) and their pointer coordinates are halved back to skin space. The playlist
    /// never doubles, as in classic Winamp.
    double_size: bool,
    /// Polled each tick for the current track rows + playing index, to keep the playlist in sync.
    playlist_source: PlaylistSource,
    /// Non-blocking application-owned worker poller. Results are applied only on this UI thread.
    external_source: ExternalSource,
    /// Set once the main window has had its first `configure`, so the timer never attaches a buffer
    /// before the surface is mapped.
    configured: bool,
    exit: bool,
}

impl App {
    fn session_state(&self) -> SessionState {
        let playlist_width = u32::try_from(self.pl_size.0)
            .unwrap_or(xubamp_skin::sprites::PLEDIT_W as u32)
            .max(xubamp_skin::sprites::PLEDIT_W as u32);
        let playlist_height = u32::try_from(self.pl_size.1)
            .unwrap_or(xubamp_skin::sprites::PLEDIT_H as u32)
            .max(xubamp_skin::sprites::PLEDIT_H as u32);
        SessionState {
            panes: PaneLayout {
                main_shaded: self.state.shade,
                equalizer_open: self.equalizer.is_some(),
                equalizer_position: (self.equalizer_position.x, self.equalizer_position.y),
                playlist_open: self.playlist.is_some(),
                playlist_shaded: self.playlist_state.shade,
                playlist_position: (self.pl_position.x, self.pl_position.y),
                playlist_size: (playlist_width, playlist_height),
            },
            equalizer_enabled: self.equalizer_state.enabled,
            equalizer_shaded: self.equalizer_state.shade,
            equalizer_preamp_db: self.equalizer_state.preamp_db,
            equalizer_bands_db: self.equalizer_state.bands_db,
            time_display: self.state.time_display,
            scroll_title: self.state.scroll_title,
            double_size: self.double_size,
            visualization_mode: self.state.vis.mode,
            visualization_show_peaks: self.state.vis.show_peaks,
            analyzer_style: self.state.vis.analyzer_style,
            band_width: self.state.vis.band_width,
            oscilloscope_style: self.state.vis.osc_style,
            bar_falloff: self.state.vis.bar_falloff,
            peak_falloff: self.state.vis.peak_falloff,
            refresh_rate: self.state.vis.refresh_rate,
        }
    }

    /// The main window's pixel scale: 2 in classic double-size mode, else 1. Composition and
    /// hit-testing stay in skin space; only the uploaded buffer and pointer division scale.
    fn scale(&self) -> i32 {
        if self.double_size {
            2
        } else {
            1
        }
    }

    /// The equalizer's pixel scale. Classic Winamp doubles the equalizer with the main window
    /// (the "linked" behaviour); the playlist never doubles.
    fn eq_scale(&self) -> i32 {
        self.scale()
    }

    /// The main pane's rectangle at the origin, in surface pixels: skin size times the scale,
    /// honoring windowshade.
    fn main_rect(&self) -> panes::Rect {
        let h = if self.state.shade {
            xubamp_skin::sprites::MAIN_SHADE_H
        } else {
            xubamp_skin::sprites::MAIN_H
        };
        panes::Rect {
            x: 0,
            y: 0,
            width: xubamp_skin::sprites::MAIN_W * self.scale(),
            height: h * self.scale(),
        }
    }

    /// The equalizer pane's rectangle at its current position, in surface pixels.
    fn equalizer_rect(&self) -> panes::Rect {
        let h = if self.equalizer_state.shade {
            xubamp_skin::sprites::EQ_SHADE_H
        } else {
            xubamp_skin::sprites::EQ_H
        };
        panes::Rect::at(
            self.equalizer_position,
            xubamp_skin::sprites::EQ_W * self.eq_scale(),
            h * self.eq_scale(),
        )
    }

    /// Enable or disable classic double-size: resize the toplevel to the scaled fixed size,
    /// re-dock the child panes across the size change (so a pane attached to an edge stays
    /// attached), and push scaled buffers.
    fn set_double_size(&mut self, on: bool) {
        if self.double_size == on {
            return;
        }
        let old_main = self.main_rect();
        let old_equalizer = self.equalizer_rect();
        self.double_size = on;
        // Mirror into the render state so the clutterbar's D stays lit while doubled.
        self.state.double_size = on;
        let new_main = self.main_rect();

        self.equalizer_position =
            panes::preserve_resize_attachment(old_equalizer, old_main, new_main);
        let new_equalizer = self.equalizer_rect();
        let playlist_h = if self.playlist_state.shade {
            xubamp_skin::sprites::PLEDIT_SHADE_H
        } else {
            self.pl_size.1
        };
        let playlist_rect = panes::Rect::at(self.pl_position, self.pl_size.0, playlist_h);
        let after_main = panes::preserve_resize_attachment(playlist_rect, old_main, new_main);
        let playlist_rect = panes::Rect::at(after_main, self.pl_size.0, playlist_h);
        self.pl_position =
            panes::preserve_resize_attachment(playlist_rect, old_equalizer, new_equalizer);
        if let Some(equalizer) = &mut self.equalizer {
            equalizer.position = self.equalizer_position;
            equalizer
                .subsurface
                .set_position(self.equalizer_position.x, self.equalizer_position.y);
        }
        if let Some(playlist) = &mut self.playlist {
            playlist.position = self.pl_position;
            playlist
                .subsurface
                .set_position(self.pl_position.x, self.pl_position.y);
        }

        let (w, h) = (new_main.width as u32, new_main.height as u32);
        self.window.set_min_size(Some((w, h)));
        self.window.set_max_size(Some((w, h)));
        self.window.set_window_geometry(0, 0, w, h);
        self.window.commit();
        if self.configured {
            self.redraw();
            self.redraw_equalizer();
        }
        self.sync_preferences_from_ui();
    }

    /// Recompose the frame from the current UI state and push it to the screen. Cheap (the
    /// window is 275x116), so we just rebuild the whole frame on any state change.
    fn redraw(&mut self) {
        self.fb = compose_main_window(&self.skin, &self.state);
        self.draw();
    }

    /// Carry out the redraw and command side effects of a pointer [`hit::Outcome`]. The
    /// `start_move` side effect is handled at the press site (it needs the event serial).
    fn apply(&mut self, outcome: hit::Outcome) {
        if outcome.redraw {
            self.redraw();
        }
        if let Some(command) = outcome.command {
            match command {
                hit::Command::Volume(volume) => {
                    self.equalizer_state.volume = volume;
                    self.redraw_equalizer();
                }
                hit::Command::Balance(balance) => {
                    self.equalizer_state.balance = balance;
                    self.redraw_equalizer();
                }
                _ => {}
            }
            (self.on_command)(command);
        }
        if let Some(action) = outcome.window {
            match action {
                hit::TitleButton::Close => self.exit = true,
                hit::TitleButton::Minimize => self.window.set_minimized(),
                hit::TitleButton::Shade => self.toggle_shade(),
                hit::TitleButton::Options => self.open_main_menu_at(panes::Point {
                    // Menu anchors live in surface pixels, so the button's skin-space corner is
                    // scaled up in double-size mode.
                    x: xubamp_skin::sprites::TITLE_BUTTONS_PRESSED[0].dst_x * self.scale(),
                    y: hit::TITLEBAR_H * self.scale(),
                }),
            }
        }
        if let Some(t) = outcome.toggle {
            match t {
                hit::WindowToggle::Playlist => self.toggle_playlist(),
                hit::WindowToggle::Equalizer => self.toggle_equalizer(),
            }
        }
        if let Some(b) = outcome.clutter {
            let scale = self.scale();
            match b {
                hit::ClutterButton::Options => {
                    // Pop the options menu just right of the bar, like the O button always did.
                    self.open_main_menu_at(panes::Point {
                        x: (xubamp_skin::sprites::CLUTTER_X + 8) * scale,
                        y: xubamp_skin::sprites::CLUTTER_Y * scale,
                    });
                }
                hit::ClutterButton::AlwaysOnTop => {
                    // Wayland gives clients no say in stacking; tell the user where the real
                    // control lives instead of silently doing nothing.
                    self.show_notice("ALWAYS ON TOP: USE YOUR COMPOSITOR (SUPER+RIGHT-CLICK)");
                }
                hit::ClutterButton::FileInfo => self.open_file_info(FileInfoQuery::Current),
                hit::ClutterButton::DoubleSize => self.set_double_size(!self.double_size),
                hit::ClutterButton::Visualization => {
                    self.open_visualization_menu_at(panes::Point {
                        x: (xubamp_skin::sprites::CLUTTER_X + 8) * scale,
                        y: (xubamp_skin::sprites::CLUTTER_Y + 33) * scale,
                    });
                }
            }
        }
        self.sync_preferences_from_ui();
    }

    /// Show a short-lived notice in the marquee (2 seconds), replacing the title.
    fn show_notice(&mut self, notice: &str) {
        self.state.notice = Some(notice.to_owned());
        self.notice_until = Some(Instant::now() + NOTICE_DURATION);
        self.redraw();
    }

    fn sync_preferences_from_ui(&mut self) {
        let time = match self.state.time_display {
            hit::TimeDisplay::Elapsed => preferences::TimeDisplay::Elapsed,
            hit::TimeDisplay::Remaining => preferences::TimeDisplay::Remaining,
        };
        let visualization = match self.state.vis.mode {
            VisMode::Bars => preferences::VisualizationMode::Spectrum,
            VisMode::Oscilloscope => preferences::VisualizationMode::Oscilloscope,
            VisMode::Off => preferences::VisualizationMode::Off,
        };
        let changed = self.preferences_state.model.display_time != time
            || self.preferences_state.model.display_scroll_title != self.state.scroll_title
            || self.preferences_state.model.display_double_size != self.double_size
            || self.preferences_state.model.visualization_mode != visualization
            || self.preferences_state.model.visualization_show_peaks != self.state.vis.show_peaks;
        if !changed {
            return;
        }
        self.preferences_state.model.display_time = time;
        self.preferences_state.model.display_scroll_title = self.state.scroll_title;
        self.preferences_state.model.display_double_size = self.double_size;
        self.preferences_state.model.visualization_mode = visualization;
        self.preferences_state.model.visualization_show_peaks = self.state.vis.show_peaks;
        self.redraw_preferences();
    }

    /// Toggle windowshade (collapsed) mode: flip the flag, pin the toplevel to the new fixed size,
    /// and immediately attach a matching buffer. Size hints do not require the compositor to send a
    /// new configure, so waiting for one can leave the old-size surface visible indefinitely.
    fn toggle_shade(&mut self) {
        let old_main = self.main_rect();
        self.state.shade = !self.state.shade;
        let new_main = self.main_rect();

        // Preserve the direct pane graph through the main height change, including a playlist
        // attached below an equalizer which itself is attached below the main pane. Positions are
        // updated even while a pane is closed so reopening stays docked.
        let visible_playlist_h = if self.playlist_state.shade {
            xubamp_skin::sprites::PLEDIT_SHADE_H
        } else {
            self.pl_size.1
        };
        let old_equalizer = self.equalizer_rect();
        self.equalizer_position =
            panes::preserve_resize_attachment(old_equalizer, old_main, new_main);
        let new_equalizer = self.equalizer_rect();
        let playlist_rect = panes::Rect::at(self.pl_position, self.pl_size.0, visible_playlist_h);
        let after_main = panes::preserve_resize_attachment(playlist_rect, old_main, new_main);
        let playlist_rect = panes::Rect::at(after_main, self.pl_size.0, visible_playlist_h);
        self.pl_position =
            panes::preserve_resize_attachment(playlist_rect, old_equalizer, new_equalizer);
        if let Some(equalizer) = &mut self.equalizer {
            equalizer.position = self.equalizer_position;
            equalizer
                .subsurface
                .set_position(self.equalizer_position.x, self.equalizer_position.y);
        }
        if let Some(playlist) = &mut self.playlist {
            playlist.position = self.pl_position;
            playlist
                .subsurface
                .set_position(self.pl_position.x, self.pl_position.y);
        }

        let (w, h) = (new_main.width as u32, new_main.height as u32);
        self.window.set_min_size(Some((w, h)));
        self.window.set_max_size(Some((w, h)));
        self.window.set_window_geometry(0, 0, w, h);
        self.window.commit();
        if self.configured {
            self.redraw();
        }
    }

    /// Whether the visualizer should be animating from live audio right now: configured, expanded (no
    /// visualizer shows in the collapsed strip), a palette present, a mode other than Off, and audio
    /// playing. While this holds the redraw timer steps it at the refresh-rate cadence; otherwise
    /// the timer settles it to baseline.
    fn animating(&self) -> bool {
        self.configured
            && !self.state.shade
            && self.playing
            && self.skin.viscolor.is_some()
            && self.state.vis.mode != VisMode::Off
    }

    /// Poll the playback clock (updating [`Self::playing`]) and step the marquee on its own ~100 ms
    /// wall clock. Returns whether anything the display shows (time, marquee) changed. Does NOT step
    /// the visualizer; callers do that when appropriate.
    fn step_clock_and_marquee(&mut self) -> bool {
        let pb = (self.playback_source)();
        self.playing = pb.playing;
        self.stopped = pb.stopped;
        let mut changed = hit::on_tick(&mut self.state, pb);
        // Expire a marquee notice so the title takes the strip back.
        if self.notice_until.is_some_and(|until| Instant::now() >= until) {
            self.notice_until = None;
            self.state.notice = None;
            changed = true;
        }
        // The marquee steps on its OWN 100 ms clock, not once per redraw: the visualizer timer
        // redraws up to ~60 times a second, and stepping the title every frame would scroll it
        // far too fast. Only skins with text.bmp render a marquee; the collapsed strip scrolls
        // over its own narrower width.
        if self.state.scroll_title
            && self.skin.text.is_some()
            && marquee::is_scrolling_in(&self.state.title, self.title_strip_width())
        {
            let strip_width = self.title_strip_width();
            let elapsed = self.last_marquee.elapsed();
            if elapsed >= MARQUEE_TICK {
                changed |= marquee::advance_in(&mut self.state, strip_width);
                self.last_marquee = if elapsed < MARQUEE_TICK * 2 {
                    self.last_marquee + MARQUEE_TICK
                } else {
                    Instant::now()
                };
            }
        }
        changed
    }

    /// Step the visualizer, returning whether its drawing changed. No-op (returns `false`) when the
    /// skin ships no palette or the mode is Off. While PLAYING it animates from live samples; while
    /// STOPPED it advances with silence so it decays to the baseline (a reset); while merely PAUSED
    /// it does nothing, freezing on its last frame.
    fn step_vis(&mut self) -> bool {
        // No visualizer shows in the collapsed strip, so there is nothing to step while shaded.
        if self.state.shade || self.skin.viscolor.is_none() || self.state.vis.mode == VisMode::Off {
            return false;
        }
        if self.playing {
            (self.sample_source)(&mut self.vis_samples);
            let period = frame_fallback(self.state.vis.refresh_rate).as_millis() as f32;
            self.state.vis.advance(&self.vis_samples, period)
        } else if self.stopped {
            self.vis_samples.iter_mut().for_each(|s| *s = 0.0);
            self.state.vis.advance(&self.vis_samples, VIS_SETTLE_TICK.as_millis() as f32)
        } else {
            false // paused: frozen
        }
    }

    /// The active title strip's width: the full marquee, or the narrower windowshade strip.
    fn title_strip_width(&self) -> i32 {
        if self.state.shade {
            xubamp_skin::sprites::SHADE_TITLE_W
        } else {
            xubamp_skin::sprites::MARQUEE_W
        }
    }

    /// Advance the paused blink on its ~600ms wall clock; outside pause, leave a stale hidden
    /// phase immediately so the clock never sticks in its off beat. Returns whether the shown
    /// display changed.
    fn step_blink(&mut self) -> bool {
        if self.state.status == hit::PlayStatus::Paused {
            if self.last_blink.elapsed() >= BLINK_TICK {
                self.last_blink = Instant::now();
                return self.state.on_blink();
            }
            false
        } else {
            self.state.on_blink()
        }
    }


    /// Redraw-timer tick: keeps the clock and marquee moving and paces the visualizer, live at
    /// the refresh-rate cadence while playing, settling to baseline after a stop. Returns the
    /// next timer delay.
    fn tick(&mut self) -> Duration {
        let external = (self.external_source)();
        let external_pending = external.pending;
        for event in external.events {
            self.apply_external_event(event);
        }
        if !self.configured {
            // Nothing to draw into yet; retry soon so scrolling begins right after the first
            // configure instead of waiting out a full second.
            return external_tick_delay(MARQUEE_TICK, external_pending);
        }
        let changed = self.step_clock_and_marquee();
        // Keep the playlist window (if open) in sync with the track list and playing track.
        if self.playlist.is_some() {
            let view = (self.playlist_source)();
            // Measured against the remembered expanded height so a shaded strip restores scrolled
            // to the right place.
            if apply_playlist_view(
                &mut self.playlist_state,
                &mut self.playlist_current_id,
                view,
                self.pl_size.1,
            ) {
                self.redraw_playlist();
            }
            self.sync_playlist_clock();
        }
        let delay = if self.animating() {
            // The timer IS the visualizer's pacemaker: advance it from live samples and redraw at
            // the user's refresh-rate cadence. Compositor frame callbacks are deliberately not
            // used: their delivery is throttled or dropped at the compositor's whim (occlusion,
            // focus), which stalled the animation to a crawl.
            self.step_vis();
            self.redraw();
            // `XUBAMP_DEBUG_FPS=1` prints the achieved visualizer rate once a second, the ground
            // truth when animation pacing looks wrong on some compositor.
            if std::env::var_os("XUBAMP_DEBUG_FPS").is_some() {
                self.fps_frames += 1;
                if self.fps_since.elapsed() >= Duration::from_secs(1) {
                    eprintln!("xubamp: vis {} fps", self.fps_frames);
                    self.fps_frames = 0;
                    self.fps_since = Instant::now();
                }
            }
            frame_fallback(self.state.vis.refresh_rate)
        } else {
            // Not playing. When STOPPED the visualizer settles to baseline (step_vis advances
            // with silence and reports the change); when merely PAUSED it stays frozen. The clock
            // and marquee keep moving regardless, and the paused clock blinks.
            let vis_changed = self.step_vis();
            let blink_changed = self.step_blink();
            if changed || vis_changed || blink_changed {
                self.redraw();
            }
            if blink_changed {
                // The playlist's mini clock shares the paused blink beat.
                self.sync_playlist_clock();
            }
            if vis_changed {
                VIS_SETTLE_TICK
            } else if self.state.scroll_title
                && self.skin.text.is_some()
                && marquee::is_scrolling_in(&self.state.title, self.title_strip_width())
            {
                MARQUEE_TICK
            } else if self.state.status == hit::PlayStatus::Paused {
                // Keep ticking on the blink beat so the paused clock actually blinks.
                BLINK_TICK
            } else {
                Duration::from_secs(1)
            }
        };
        external_tick_delay(delay, external_pending)
    }

    fn apply_external_event(&mut self, event: ExternalEvent) {
        match event {
            ExternalEvent::EqualizerPreset(preset) => {
                let preset = preset.sanitized();
                self.equalizer_state.preamp_db = preset.preamp_db;
                self.equalizer_state.bands_db = preset.bands_db;
                (self.on_equalizer)(equalizer::Command::Preset {
                    preamp_db: preset.preamp_db,
                    bands_db: preset.bands_db,
                });
                self.redraw_equalizer();
            }
            ExternalEvent::SkinLoaded(skin) => self.replace_skin(*skin),
            ExternalEvent::LibraryRootChosen(root) => {
                let roots = &mut self.preferences_state.model.library_roots;
                if !roots.contains(&root) {
                    roots.push(root);
                    self.redraw_preferences();
                }
            }
        }
    }

    /// Swap every skin-backed pane as one UI-thread operation. Playback, selection, control state,
    /// geometry, and shade state live outside `Skin`, so they survive unchanged. The playlist font
    /// follows the new skin's `pledit.txt` face.
    fn replace_skin(&mut self, skin: Skin) {
        self.skin = skin;
        self.pl_font = resolve_pl_font(&self.skin);
        self.redraw();
        self.redraw_equalizer();
        self.redraw_playlist();
    }

    fn draw(&mut self) {
        let scale = self.scale() as u32;
        let (w, h) = (self.fb.width * scale, self.fb.height * scale);
        let stride = w as i32 * 4;
        let (buffer, canvas) = self
            .pool
            .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
            .expect("create wl_shm buffer");

        // Framebuffer is RGBA; wl_shm Argb8888 is BGRA in little-endian memory. Double-size
        // upscales each skin pixel to a 2x2 block on the way through.
        xubamp_render::write_bgra_scaled(&self.fb, scale, canvas);

        let surface = self.window.wl_surface().clone();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        buffer.attach_to(&surface).expect("attach buffer");
        surface.commit();
    }

    /// Whether `surface` is one of our panes or dialogs. Used only by
    /// the keyboard-focus handlers, so it is gated with them.
    #[cfg(feature = "keyboard")]
    fn is_our_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        surface == self.window.wl_surface()
            || self
                .popup_menu
                .as_ref()
                .is_some_and(|popup| surface == &popup.surface)
            || self
                .equalizer
                .as_ref()
                .is_some_and(|eq| surface == &eq.surface)
            || self
                .playlist
                .as_ref()
                .is_some_and(|pl| surface == &pl.surface)
            || self
                .jump_win
                .as_ref()
                .is_some_and(|j| surface == j.window.wl_surface())
            || self
                .preferences_win
                .as_ref()
                .is_some_and(|preferences| surface == preferences.window.wl_surface())
            || self
                .file_info_win
                .as_ref()
                .is_some_and(|info| surface == info.window.wl_surface())
    }

    fn open_equalizer(&mut self) {
        if self.equalizer.is_some() {
            return;
        }
        self.equalizer_state.sanitize();
        let fb = equalizer::compose(&self.skin, &self.equalizer_state);
        let (subsurface, surface) = self
            .subcompositor
            .create_subsurface(self.window.wl_surface().clone(), &self.qh);
        subsurface.set_position(self.equalizer_position.x, self.equalizer_position.y);
        subsurface.set_desync();
        self.window.wl_surface().commit();
        let pool = SlotPool::new(fb.width as usize * fb.height as usize * 4, &self.shm)
            .expect("equalizer pool");
        self.equalizer = Some(EqualizerWin {
            subsurface,
            surface,
            pool,
            fb,
            position: self.equalizer_position,
            drag: None,
            gesture_origin: None,
            title_last_click: None,
            shade_on_release: false,
        });
        self.state.eq_open = true;
        self.redraw();
        self.redraw_equalizer();
    }

    /// Put the equalizer back where the button press started. A close click can be
    /// delivered with a bogus motion delta and would otherwise save that jump.
    fn restore_equalizer_gesture_origin(&mut self) {
        let Some(origin) = self.equalizer.as_ref().and_then(|eq| eq.gesture_origin) else {
            return;
        };
        self.equalizer_position = origin;
        if let Some(eq) = &mut self.equalizer {
            eq.position = origin;
            eq.subsurface.set_position(origin.x, origin.y);
        }
        self.window.wl_surface().commit();
    }

    fn close_equalizer(&mut self) {
        if self
            .popup_menu
            .as_ref()
            .is_some_and(|popup| popup.owner == PopupOwner::EqualizerPresets)
        {
            self.close_popup_menu();
        }
        if let Some(equalizer) = self.equalizer.take() {
            equalizer.subsurface.destroy();
            equalizer.surface.destroy();
        }
        self.equalizer_state.pressed_button = None;
        self.equalizer_state.dragging = None;
        self.state.eq_open = false;
        self.redraw();
    }

    fn toggle_equalizer(&mut self) {
        if self.equalizer.is_some() {
            self.close_equalizer();
        } else {
            self.open_equalizer();
        }
    }

    fn redraw_equalizer(&mut self) {
        if self.equalizer.is_none() {
            return;
        }
        let fb = equalizer::compose(&self.skin, &self.equalizer_state);
        let scale = self.eq_scale() as u32;
        let equalizer = self.equalizer.as_mut().unwrap();
        equalizer.fb = fb;
        equalizer.present(scale);
    }

    fn set_equalizer_shade(&mut self, shaded: bool) {
        // Renderer actions are emitted after `EqState` flips, so derive the previous height from
        // the requested destination rather than reading the possibly-already-updated flag.
        let old_h = if shaded {
            xubamp_skin::sprites::EQ_H
        } else {
            xubamp_skin::sprites::EQ_SHADE_H
        };
        let old_eq = panes::Rect::at(
            self.equalizer_position,
            xubamp_skin::sprites::EQ_W * self.eq_scale(),
            old_h * self.eq_scale(),
        );
        self.equalizer_state.shade = shaded;
        // Keep a playlist directly attached below the equalizer attached when the EQ changes
        // height. Side-by-side panes remain fixed because the equalizer width never changes.
        let new_eq = self.equalizer_rect();
        let playlist_h = if self.playlist_state.shade {
            xubamp_skin::sprites::PLEDIT_SHADE_H
        } else {
            self.pl_size.1
        };
        let playlist = panes::Rect::at(self.pl_position, self.pl_size.0, playlist_h);
        self.pl_position = panes::preserve_resize_attachment(playlist, old_eq, new_eq);
        if let Some(playlist) = &mut self.playlist {
            playlist.position = self.pl_position;
            playlist
                .subsurface
                .set_position(self.pl_position.x, self.pl_position.y);
        }
        if let Some(equalizer) = &mut self.equalizer {
            equalizer.drag = None;
            equalizer.title_last_click = None;
        }
        self.window.wl_surface().commit();
        self.redraw_equalizer();
    }

    fn apply_equalizer(&mut self, outcome: equalizer::Outcome) {
        if let Some(command) = outcome.command {
            match command {
                equalizer::Command::Volume(volume) => {
                    self.state.volume = volume;
                    self.redraw();
                }
                equalizer::Command::Balance(balance) => {
                    self.state.balance = balance;
                    self.redraw();
                }
                _ => {}
            }
            (self.on_equalizer)(command);
        }
        if let Some(action) = outcome.action {
            match action {
                equalizer::Action::SetShade(shaded) => self.set_equalizer_shade(shaded),
                equalizer::Action::Close => {
                    self.restore_equalizer_gesture_origin();
                    self.close_equalizer();
                }
                equalizer::Action::Presets => self.open_equalizer_presets_menu(),
            }
        }
        if outcome.redraw && self.equalizer.is_some() {
            self.redraw_equalizer();
        }
    }

    /// The theme for the classic popup menus: a native Adwaita popover when a system UI font loaded,
    /// otherwise the bitmap chrome. Borrows the loaded font for the duration of one compose call.
    fn menu_theme(&self) -> menu::MenuTheme<'_> {
        match &self.ui_font {
            Some(font) => menu::MenuTheme::adwaita(self.ui_palette, font),
            None => menu::MenuTheme::classic(),
        }
    }

    fn prefs_theme(&self) -> preferences::PrefsTheme<'_> {
        match &self.ui_font {
            Some(font) => preferences::PrefsTheme::adwaita(self.ui_palette, font),
            None => preferences::PrefsTheme::classic(),
        }
    }

    fn jump_theme(&self) -> jump::JumpTheme<'_> {
        match &self.ui_font {
            Some(font) => jump::JumpTheme::adwaita(self.ui_palette, font),
            None => jump::JumpTheme::classic(),
        }
    }

    fn open_equalizer_presets_menu(&mut self) {
        let names = self
            .equalizer_presets
            .iter()
            .map(|preset| preset.name.clone());
        let Ok(model) = menu::equalizer_presets_menu(names) else {
            eprintln!(
                "xubamp: equalizer preset menu requires {} built-in presets",
                menu::CLASSIC_EQ_PRESET_COUNT
            );
            return;
        };
        let mut interaction = menu::MenuInteraction::default();
        interaction.open(&model);
        let fb = menu::compose(&model, &interaction, &self.menu_theme());
        let button = xubamp_skin::sprites::EQ_PRESETS;
        // The button's skin-space rect scales up to pane-surface pixels in double-size mode.
        let scale = self.eq_scale();
        let position = panes::Point {
            x: self.equalizer_position.x + (button.dst_x + button.src.w) * scale
                - fb.width as i32,
            y: self.equalizer_position.y + (button.dst_y + button.src.h) * scale,
        };
        self.open_popup_menu(
            PopupOwner::EqualizerPresets,
            model,
            interaction,
            fb,
            position,
        );
    }

    /// Pop the per-track context menu (right-click on a playlist row).
    fn open_playlist_track_menu_at(&mut self, position: panes::Point) {
        let model = menu::playlist_track_menu();
        let mut interaction = menu::MenuInteraction::default();
        interaction.open(&model);
        let fb = menu::compose(&model, &interaction, &self.menu_theme());
        self.open_popup_menu(PopupOwner::Main, model, interaction, fb, position);
    }

    /// Pop the Visualization submenu standalone (the clutterbar's V button).
    fn open_visualization_menu_at(&mut self, position: panes::Point) {
        let model = menu::visualization_menu(menu::MainMenuState {
            equalizer_open: self.equalizer.is_some(),
            playlist_open: self.playlist.is_some(),
            repeat: self.state.repeat_on,
            shuffle: self.state.shuffle_on,
            double_size: self.double_size,
            time_display: match self.state.time_display {
                hit::TimeDisplay::Elapsed => menu::TimeDisplay::Elapsed,
                hit::TimeDisplay::Remaining => menu::TimeDisplay::Remaining,
            },
            vis_mode: self.state.vis.mode,
            analyzer_style: self.state.vis.analyzer_style,
            band_width: self.state.vis.band_width,
            osc_style: self.state.vis.osc_style,
            show_peaks: self.state.vis.show_peaks,
        });
        let mut interaction = menu::MenuInteraction::default();
        interaction.open(&model);
        let fb = menu::compose(&model, &interaction, &self.menu_theme());
        self.open_popup_menu(PopupOwner::Main, model, interaction, fb, position);
    }

    fn open_main_menu_at(&mut self, position: panes::Point) {
        let model = menu::main_menu(menu::MainMenuState {
            equalizer_open: self.equalizer.is_some(),
            playlist_open: self.playlist.is_some(),
            repeat: self.state.repeat_on,
            shuffle: self.state.shuffle_on,
            double_size: self.double_size,
            time_display: match self.state.time_display {
                hit::TimeDisplay::Elapsed => menu::TimeDisplay::Elapsed,
                hit::TimeDisplay::Remaining => menu::TimeDisplay::Remaining,
            },
            vis_mode: self.state.vis.mode,
            analyzer_style: self.state.vis.analyzer_style,
            band_width: self.state.vis.band_width,
            osc_style: self.state.vis.osc_style,
            show_peaks: self.state.vis.show_peaks,
        });
        let mut interaction = menu::MenuInteraction::default();
        interaction.open(&model);
        let fb = menu::compose(&model, &interaction, &self.menu_theme());
        self.open_popup_menu(PopupOwner::Main, model, interaction, fb, position);
    }

    fn open_playlist_menu(&mut self, button: pledit::BottomButton) {
        if self.playlist_state.shade {
            return;
        }
        let model = match button {
            pledit::BottomButton::Add => menu::playlist_add_menu(),
            pledit::BottomButton::Rem => menu::playlist_rem_menu(),
            pledit::BottomButton::Sel => menu::playlist_sel_menu(),
            pledit::BottomButton::Misc => menu::playlist_misc_menu(),
            pledit::BottomButton::List => menu::playlist_list_menu(),
        };
        let mut interaction = menu::MenuInteraction::default();
        interaction.open(&model);
        let fb = menu::compose(&model, &interaction, &self.menu_theme());
        let Some(playlist) = self.playlist.as_ref() else {
            return;
        };
        let (bx, by, _, _) = pledit::bottom_button_rect(button, playlist.width, playlist.height);
        let position = panes::Point {
            x: playlist.position.x + bx,
            y: playlist.position.y + by - fb.height as i32,
        };
        self.open_popup_menu(
            PopupOwner::PlaylistMenu(button),
            model,
            interaction,
            fb,
            position,
        );
        self.playlist_state.pressed_menu = Some(button);
        self.redraw_playlist();
    }

    fn open_popup_menu(
        &mut self,
        owner: PopupOwner,
        model: menu::Menu<menu::ClassicMenuAction>,
        interaction: menu::MenuInteraction,
        fb: Framebuffer,
        position: panes::Point,
    ) {
        self.close_popup_menu();
        let (subsurface, surface) = self
            .subcompositor
            .create_subsurface(self.window.wl_surface().clone(), &self.qh);
        subsurface.set_position(position.x, position.y);
        subsurface.set_desync();
        // Keep the popup above every persistent pane regardless of the order those siblings were
        // opened. Reordering is latched by the parent commit below.
        if let Some(equalizer) = &self.equalizer {
            equalizer.subsurface.place_below(&surface);
        }
        if let Some(playlist) = &self.playlist {
            playlist.subsurface.place_below(&surface);
        }
        let pool = SlotPool::new(fb.width as usize * fb.height as usize * 4, &self.shm)
            .expect("popup menu pool");
        self.popup_menu = Some(PopupMenuWin {
            owner,
            subsurface,
            surface,
            pool,
            fb,
            model,
            interaction,
        });
        self.window.wl_surface().commit();
        self.redraw_popup_menu();
    }

    fn close_popup_menu(&mut self) {
        let Some(popup) = self.popup_menu.take() else {
            return;
        };
        popup.subsurface.destroy();
        popup.surface.destroy();
        if matches!(popup.owner, PopupOwner::PlaylistMenu(_)) && self.playlist_state.pressed_menu.is_some() {
            self.playlist_state.pressed_menu = None;
            self.redraw_playlist();
        }
        // Destroying the popup subsurface is parent-latched state on the compositor: it only takes
        // effect on the parent's next commit. Repaint the main window so the dismissed menu leaves
        // the screen immediately, mirroring close_equalizer/close_playlist. Without this the menu
        // stays painted and the whole view looks frozen until the next input or clock tick, which is
        // exactly what made "File..."/"Load Skin"/"Add" and click-away appear to do nothing.
        if self.configured {
            self.redraw();
        }
    }

    fn redraw_popup_menu(&mut self) {
        // Build the theme from the font/palette fields before borrowing popup_menu mutably, so the
        // immutable font borrow and the mutable popup borrow stay on disjoint fields.
        let theme = match &self.ui_font {
            Some(font) => menu::MenuTheme::adwaita(self.ui_palette, font),
            None => menu::MenuTheme::classic(),
        };
        let Some(popup) = &mut self.popup_menu else {
            return;
        };
        popup.fb = menu::compose(&popup.model, &popup.interaction, &theme);
        popup.present();
    }

    fn apply_popup_outcome(&mut self, outcome: menu::MenuOutcome<menu::ClassicMenuAction>) {
        match outcome {
            menu::MenuOutcome::Unchanged => {}
            menu::MenuOutcome::Redraw => self.redraw_popup_menu(),
            menu::MenuOutcome::Dismissed => self.close_popup_menu(),
            menu::MenuOutcome::Activated(action) => {
                self.close_popup_menu();
                self.activate_popup_action(action);
            }
        }
    }

    fn activate_popup_action(&mut self, action: menu::ClassicMenuAction) {
        match action {
            menu::ClassicMenuAction::OpenMedia => (self.on_menu)(MenuRequest::OpenMedia),
            menu::ClassicMenuAction::Play => {
                (self.on_command)(hit::Command::Transport(hit::Transport::Play));
            }
            menu::ClassicMenuAction::Previous => {
                (self.on_command)(hit::Command::Transport(hit::Transport::Prev));
            }
            menu::ClassicMenuAction::Pause => {
                (self.on_command)(hit::Command::Transport(hit::Transport::Pause));
            }
            menu::ClassicMenuAction::Stop => {
                (self.on_command)(hit::Command::Transport(hit::Transport::Stop));
            }
            menu::ClassicMenuAction::Next => {
                (self.on_command)(hit::Command::Transport(hit::Transport::Next));
            }
            menu::ClassicMenuAction::ToggleEqualizer => self.toggle_equalizer(),
            menu::ClassicMenuAction::TogglePlaylistEditor => self.toggle_playlist(),
            menu::ClassicMenuAction::ToggleDoubleSize => {
                self.set_double_size(!self.double_size);
            }
            menu::ClassicMenuAction::PlaylistAddLibrary => {
                let roots = self.preferences_state.model.library_roots.clone();
                if roots.is_empty() {
                    self.show_notice("AUDIO LIBRARY IS EMPTY: ADD FOLDERS IN PREFERENCES");
                } else {
                    let recurse = self.preferences_state.model.library_recurse;
                    (self.on_menu)(MenuRequest::AddLibrary { roots, recurse });
                }
            }
            menu::ClassicMenuAction::ToggleRepeat => {
                (self.on_command)(hit::Command::ToggleMode(hit::ModeButton::Repeat));
            }
            menu::ClassicMenuAction::ToggleShuffle => {
                (self.on_command)(hit::Command::ToggleMode(hit::ModeButton::Shuffle));
            }
            menu::ClassicMenuAction::BackFiveSeconds => {
                let outcome = hit::on_key(&mut self.state, hit::KeyPress::Left, false);
                self.apply(outcome);
            }
            menu::ClassicMenuAction::ForwardFiveSeconds => {
                let outcome = hit::on_key(&mut self.state, hit::KeyPress::Right, false);
                self.apply(outcome);
            }
            menu::ClassicMenuAction::BackTenTracks => {
                (self.on_command)(hit::Command::SkipTracks(-10));
            }
            menu::ClassicMenuAction::ForwardTenTracks => {
                (self.on_command)(hit::Command::SkipTracks(10));
            }
            menu::ClassicMenuAction::ShowElapsedTime => {
                self.set_time_display(hit::TimeDisplay::Elapsed);
            }
            menu::ClassicMenuAction::ShowRemainingTime => {
                self.set_time_display(hit::TimeDisplay::Remaining);
            }
            menu::ClassicMenuAction::OpenPreferences => self.open_preferences(),
            menu::ClassicMenuAction::SetVisualizationMode(mode) => {
                if self.state.vis.mode != mode {
                    self.state.vis.mode = mode;
                    self.redraw();
                    self.sync_preferences_from_ui();
                }
            }
            menu::ClassicMenuAction::SetAnalyzerStyle(style) => {
                if self.state.vis.analyzer_style != style {
                    self.state.vis.analyzer_style = style;
                    self.redraw();
                }
            }
            menu::ClassicMenuAction::SetBandWidth(width) => {
                if self.state.vis.band_width != width {
                    self.state.vis.band_width = width;
                    self.redraw();
                }
            }
            menu::ClassicMenuAction::SetOscilloscopeStyle(style) => {
                if self.state.vis.osc_style != style {
                    self.state.vis.osc_style = style;
                    self.redraw();
                }
            }
            menu::ClassicMenuAction::ToggleVisualizationPeaks => {
                self.state.vis.show_peaks = !self.state.vis.show_peaks;
                self.redraw();
                self.sync_preferences_from_ui();
            }
            menu::ClassicMenuAction::UseBaseSkin => {
                self.replace_skin(default_skin());
                (self.on_menu)(MenuRequest::Action(action));
            }
            menu::ClassicMenuAction::Exit => self.exit = true,
            menu::ClassicMenuAction::EqualizerLoadPreset(index) => {
                let Some(preset) = self.equalizer_presets.get(index).cloned() else {
                    return;
                };
                self.apply_external_event(ExternalEvent::EqualizerPreset(preset));
            }
            menu::ClassicMenuAction::EqualizerSaveAs => {
                (self.on_menu)(MenuRequest::SaveEqualizer(equalizer::Preset {
                    name: "Custom".to_owned(),
                    preamp_db: self.equalizer_state.preamp_db,
                    bands_db: self.equalizer_state.bands_db,
                }));
            }
            // Selection lives entirely in the window layer, so these mutate the pane state directly.
            menu::ClassicMenuAction::PlaylistSelectAll => {
                if self.playlist_state.select_all() {
                    self.redraw_playlist();
                }
            }
            menu::ClassicMenuAction::PlaylistSelectNone => {
                if self.playlist_state.select_none() {
                    self.redraw_playlist();
                }
            }
            menu::ClassicMenuAction::PlaylistSelectInvert => {
                if self.playlist_state.invert_selection() {
                    self.redraw_playlist();
                }
            }
            menu::ClassicMenuAction::PlaylistFileInfo => {
                // The first selected row, else the playing row, else the first row.
                let target = self
                    .playlist_state
                    .selected
                    .iter()
                    .min()
                    .copied()
                    .or(self.playlist_state.current)
                    .unwrap_or(0);
                self.open_file_info(FileInfoQuery::Row(target));
            }
            // Everything else mutates the player, so route it to the application layer with the
            // current selection (as display-row indices) attached.
            menu::ClassicMenuAction::PlaylistPlaySelected => {
                if let Some(&row) = self.playlist_state.selected.iter().min() {
                    (self.on_command)(hit::Command::PlayIndex(row));
                }
            }
            menu::ClassicMenuAction::PlaylistRemoveSelected => {
                self.request_playlist(PlaylistRequest::RemoveSelected(self.selected_rows()));
            }
            menu::ClassicMenuAction::PlaylistCrop => {
                self.request_playlist(PlaylistRequest::Crop(self.selected_rows()));
            }
            menu::ClassicMenuAction::PlaylistRemoveAll
            | menu::ClassicMenuAction::PlaylistNewList => {
                self.request_playlist(PlaylistRequest::RemoveAll);
            }
            menu::ClassicMenuAction::PlaylistRemoveDead => {
                self.request_playlist(PlaylistRequest::RemoveDead);
            }
            menu::ClassicMenuAction::PlaylistSortTitle => {
                self.request_playlist(PlaylistRequest::Sort(PlaylistSort::Title));
            }
            menu::ClassicMenuAction::PlaylistSortFilename => {
                self.request_playlist(PlaylistRequest::Sort(PlaylistSort::Filename));
            }
            menu::ClassicMenuAction::PlaylistSortPath => {
                self.request_playlist(PlaylistRequest::Sort(PlaylistSort::Path));
            }
            menu::ClassicMenuAction::PlaylistReverse => {
                self.request_playlist(PlaylistRequest::Reverse);
            }
            menu::ClassicMenuAction::PlaylistRandomize => {
                self.request_playlist(PlaylistRequest::Randomize);
            }
            menu::ClassicMenuAction::PlaylistSaveList => {
                self.request_playlist(PlaylistRequest::Save);
            }
            menu::ClassicMenuAction::PlaylistLoadList => {
                self.request_playlist(PlaylistRequest::Load);
            }
            action => (self.on_menu)(MenuRequest::Action(action)),
        }
    }

    /// The current playlist selection as display-row indices, in ascending order.
    fn selected_rows(&self) -> Vec<usize> {
        let mut rows = self.playlist_state.selected.clone();
        rows.sort_unstable();
        rows
    }

    /// Emit a playlist mutation to the application layer. The playlist rows resync on the next tick
    /// via `playlist_source`, so the pane repaints without any extra redraw here.
    fn request_playlist(&mut self, request: PlaylistRequest) {
        (self.on_menu)(MenuRequest::Playlist(request));
    }

    /// Append the files named by a completed `text/uri-list` transfer. A payload that is not UTF-8,
    /// or that named only folders and dead links, adds nothing.
    fn add_dropped_files(&mut self, payload: &[u8]) {
        let Ok(text) = std::str::from_utf8(payload) else {
            eprintln!("xubamp: the dropped file list is not valid UTF-8");
            return;
        };
        let files = dropped_files(text);
        if files.is_empty() {
            return;
        }
        self.request_playlist(PlaylistRequest::AddFiles(files));
    }

    fn set_time_display(&mut self, display: hit::TimeDisplay) {
        if self.state.time_display != display {
            self.state.time_display = display;
            self.redraw();
            self.sync_playlist_clock();
            self.sync_preferences_from_ui();
        }
    }

    /// Keep the playlist window's live mini clock in step with the main clock (same
    /// elapsed/remaining representation, same paused blink); redraws the playlist only when the
    /// shown value changes.
    fn sync_playlist_clock(&mut self) {
        if self.playlist.is_none() {
            return;
        }
        let clock = if self.state.blink_hides() {
            None
        } else {
            self.state.displayed_time()
        };
        let negative = self.state.time_display == hit::TimeDisplay::Remaining;
        if self.playlist_state.clock != clock || self.playlist_state.clock_negative != negative {
            self.playlist_state.clock = clock;
            self.playlist_state.clock_negative = negative;
            self.redraw_playlist();
        }
    }

    #[cfg(feature = "keyboard")]
    fn toggle_time_display(&mut self) {
        let display = match self.state.time_display {
            hit::TimeDisplay::Elapsed => hit::TimeDisplay::Remaining,
            hit::TimeDisplay::Remaining => hit::TimeDisplay::Elapsed,
        };
        self.set_time_display(display);
    }

    fn popup_menu_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        if matches!(kind, PointerEventKind::Enter { .. }) {
            if let Some(pointer) = &self.pointer {
                let _ = pointer.set_cursor(conn, CursorIcon::Default);
            }
        }
        let Some(popup) = &mut self.popup_menu else {
            return;
        };
        let outcome = match kind {
            PointerEventKind::Motion { .. } | PointerEventKind::Enter { .. } => {
                popup.interaction.pointer_move(&popup.model, x, y)
            }
            PointerEventKind::Press { button, .. } if *button == BTN_LEFT => {
                popup.interaction.pointer_press(&popup.model, x, y)
            }
            PointerEventKind::Release { button, .. } if *button == BTN_LEFT => {
                popup.interaction.pointer_release(&popup.model, x, y)
            }
            _ => menu::MenuOutcome::Unchanged,
        };
        self.apply_popup_outcome(outcome);
    }

    /// Open the playlist child pane if it is not already open, and light the PL button on the main
    /// window. No-op if already open.
    fn open_playlist(&mut self) {
        if self.playlist.is_some() {
            return;
        }
        // Reopen at the remembered position and expanded width; a shaded playlist keeps that width
        // but maps only its 14px strip.
        let ((w, h), _) =
            playlist_configured_size(self.playlist_state.shade, self.pl_size, (None, None));
        let fb = pledit::compose(&self.skin, &self.playlist_state, self.pl_font.as_ref(), w, h);
        let (subsurface, surface) = self
            .subcompositor
            .create_subsurface(self.window.wl_surface().clone(), &self.qh);
        subsurface.set_position(self.pl_position.x, self.pl_position.y);
        // The playlist is static and can publish independently of the visualizer-driven parent.
        subsurface.set_desync();
        // A subsurface position is parent state and takes effect on the parent's next commit.
        self.window.wl_surface().commit();
        let pool = SlotPool::new(w as usize * h as usize * 4, &self.shm).expect("playlist pool");
        self.playlist = Some(PlaylistWin {
            subsurface,
            surface,
            pool,
            fb,
            position: self.pl_position,
            width: w,
            height: h,
            drag: None,
            gesture_origin: None,
            resize: None,
            title_last_click: None,
            shade_on_release: false,
            grip_hover: false,
            scrollbar_drag: false,
            row_drag: None,
        });
        self.state.pl_open = true;
        self.redraw(); // relight the PL button on the main window
        self.redraw_playlist();
    }

    /// Put the playlist back where the button press started. A close click can be
    /// delivered with a bogus motion delta and would otherwise save that jump.
    fn restore_playlist_gesture_origin(&mut self) {
        let Some(origin) = self.playlist.as_ref().and_then(|pl| pl.gesture_origin) else {
            return;
        };
        self.pl_position = origin;
        if let Some(pl) = &mut self.playlist {
            pl.position = origin;
            pl.subsurface.set_position(origin.x, origin.y);
        }
        self.window.wl_surface().commit();
    }

    /// Close the playlist pane and dim the PL button.
    fn close_playlist(&mut self) {
        if self
            .popup_menu
            .as_ref()
            .is_some_and(|popup| matches!(popup.owner, PopupOwner::PlaylistMenu(_)))
        {
            self.close_popup_menu();
        }
        if let Some(playlist) = self.playlist.take() {
            playlist.subsurface.destroy();
            playlist.surface.destroy();
        }
        self.playlist_state.pressed_title = None;
        // With the pane gone the arrow keys belong to the volume again.
        if self.active_pane == Pane::Playlist {
            self.active_pane = Pane::Main;
        }
        self.dnd_on_playlist = false;
        self.state.pl_open = false;
        self.redraw();
    }

    fn toggle_playlist(&mut self) {
        if self.playlist.is_some() {
            self.close_playlist();
        } else {
            self.open_playlist();
        }
    }

    /// Toggle the playlist's own windowshade without losing its expanded resize. The child surface
    /// is resized immediately, independent of compositor configure events.
    fn toggle_playlist_shade(&mut self) {
        if self.playlist.is_none() {
            return;
        }
        let old_h = self
            .playlist
            .as_ref()
            .map_or(self.pl_size.1, |playlist| playlist.height);
        self.playlist_state.shade = !self.playlist_state.shade;
        self.playlist_state.pressed_title = None;
        let ((w, h), expanded) =
            playlist_configured_size(self.playlist_state.shade, self.pl_size, (None, None));
        self.pl_size = expanded;

        let old_playlist = panes::Rect::at(self.pl_position, w, old_h);
        let new_playlist = panes::Rect::at(self.pl_position, w, h);
        let equalizer_h = if self.equalizer_state.shade {
            xubamp_skin::sprites::EQ_SHADE_H
        } else {
            xubamp_skin::sprites::EQ_H
        };
        let equalizer = panes::Rect::at(
            self.equalizer_position,
            xubamp_skin::sprites::EQ_W,
            equalizer_h,
        );
        self.equalizer_position =
            panes::preserve_resize_attachment(equalizer, old_playlist, new_playlist);
        if let Some(equalizer) = &mut self.equalizer {
            equalizer.position = self.equalizer_position;
            equalizer
                .subsurface
                .set_position(self.equalizer_position.x, self.equalizer_position.y);
        }

        if let Some(pl) = &mut self.playlist {
            pl.width = w;
            pl.height = h;
            pl.position = self.pl_position;
            pl.drag = None;
            pl.resize = None;
            pl.title_last_click = None;
            pl.grip_hover = false;
            pl.subsurface
                .set_position(self.pl_position.x, self.pl_position.y);
            self.window.wl_surface().commit();
        }
        self.redraw_playlist();
    }

    /// Recompose and present the playlist pane from `playlist_state`, if it is open.
    fn redraw_playlist(&mut self) {
        let Some((w, h)) = self.playlist.as_ref().map(|pl| (pl.width, pl.height)) else {
            return;
        };
        let fb = pledit::compose(&self.skin, &self.playlist_state, self.pl_font.as_ref(), w, h);
        let pl = self.playlist.as_mut().unwrap();
        pl.fb = fb;
        pl.present();
    }

    fn equalizer_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        // `x`/`y` are raw pane-surface pixels (drag/snap geometry works in that space); the
        // skin hit-testing coordinates are halved back to skin space in double-size mode.
        let (hx, hy) = (x / self.eq_scale(), y / self.eq_scale());
        match kind {
            PointerEventKind::Enter { .. } => {
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, .. } if *button == BTN_LEFT => {
                if let Some(eq) = &mut self.equalizer {
                    eq.gesture_origin = Some(eq.position);
                }
                let outcome = equalizer::on_press(&mut self.equalizer_state, hx, hy);
                // Title-bar and dead-area presses both arm a pane drag; only a title-bar press
                // takes part in the double-click shade toggle, and that toggle is deferred to the
                // release so a quick click-then-drag still drags.
                if outcome.start_move {
                    if let Some(eq) = &mut self.equalizer {
                        eq.drag = Some(PaneDrag {
                            press: panes::Point {
                                x: eq.position.x + x,
                                y: eq.position.y + y,
                            },
                            origin: eq.position,
                            moved: false,
                        });
                        if outcome.title_band {
                            let now = Instant::now();
                            let double = eq
                                .title_last_click
                                .is_some_and(|at| now.duration_since(at) < DOUBLE_CLICK);
                            if double {
                                eq.title_last_click = None;
                                eq.shade_on_release = true;
                            } else {
                                eq.title_last_click = Some(now);
                            }
                        } else {
                            eq.title_last_click = None;
                        }
                    }
                }
                self.apply_equalizer(outcome);
            }
            PointerEventKind::Motion { .. } => {
                let drag_snapshot = self
                    .equalizer
                    .as_ref()
                    .and_then(|eq| eq.drag.map(|drag| (drag, eq.position)));
                if let Some((mut drag, current)) = drag_snapshot {
                    let pointer = panes::Point {
                        x: current.x + x,
                        y: current.y + y,
                    };
                    let dx = pointer.x - drag.press.x;
                    let dy = pointer.y - drag.press.y;
                    let step_x = drag.origin.x + dx - current.x;
                    let step_y = drag.origin.y + dy - current.y;
                    if !pane_drag_step_ok(step_x, step_y) {
                        return;
                    }
                    if drag.moved || hit::exceeds_move_threshold(dx, dy) {
                        drag.moved = true;
                        let template = self.equalizer_rect();
                        let proposed = panes::Rect {
                            x: drag.origin.x + dx,
                            y: drag.origin.y + dy,
                            ..template
                        };
                        let mut stationary = vec![self.main_rect()];
                        if let Some(playlist) = &self.playlist {
                            stationary.push(panes::Rect::at(
                                playlist.position,
                                playlist.width,
                                playlist.height,
                            ));
                        }
                        let position = panes::snap_to_many(proposed, &stationary);
                        self.equalizer_position = position;
                        if let Some(eq) = &mut self.equalizer {
                            eq.position = position;
                            eq.drag = Some(drag);
                            eq.title_last_click = None;
                            eq.shade_on_release = false;
                            eq.subsurface.set_position(position.x, position.y);
                        }
                        self.window.wl_surface().commit();
                    }
                    return;
                }
                let outcome = equalizer::on_motion(&mut self.equalizer_state, hx, hy);
                self.apply_equalizer(outcome);
            }
            PointerEventKind::Release { button, .. } if *button == BTN_LEFT => {
                let mut toggle_shade = false;
                if let Some(eq) = &mut self.equalizer {
                    eq.drag = None;
                    // A release that completed a title-bar double-click (without becoming a drag)
                    // toggles the compact strip now.
                    toggle_shade = std::mem::take(&mut eq.shade_on_release);
                }
                let outcome = equalizer::on_release(&mut self.equalizer_state, hx, hy);
                self.apply_equalizer(outcome);
                if toggle_shade {
                    self.set_equalizer_shade(!self.equalizer_state.shade);
                }
            }
            PointerEventKind::Leave { .. } => {
                let active_drag = self
                    .equalizer
                    .as_ref()
                    .is_some_and(|equalizer| equalizer.drag.is_some());
                if !active_drag {
                    if let Some(eq) = &mut self.equalizer {
                        eq.title_last_click = None;
                        eq.shade_on_release = false;
                    }
                }
                if equalizer::on_leave(&mut self.equalizer_state) {
                    self.redraw_equalizer();
                }
            }
            _ => {}
        }
    }

    /// Pointer handling for the playlist window: title buttons, title-bar drag/double-click shade,
    /// expanded and shaded resize grips, list interaction, and cursor feedback.
    fn playlist_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        match kind {
            PointerEventKind::Enter { .. } => {
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, .. } if *button == BTN_LEFT => {
                let Some((width, height)) = self.playlist.as_ref().map(|pl| (pl.width, pl.height))
                else {
                    return;
                };
                if let Some(pl) = &mut self.playlist {
                    pl.gesture_origin = Some(pl.position);
                }
                match pledit::region_at(&self.playlist_state, width, height, x, y) {
                    pledit::Region::TitleButton(button) => {
                        self.playlist_state.pressed_title = Some(button);
                        if let Some(pl) = &mut self.playlist {
                            pl.drag = None;
                            pl.resize = None;
                            pl.title_last_click = None;
                        }
                        self.redraw_playlist();
                    }
                    pledit::Region::Resize => {
                        // Child panes are client-positioned. Record the pointer in parent-surface
                        // coordinates so resizing remains stable while motion is reported relative
                        // to this child surface.
                        if let Some(pl) = &mut self.playlist {
                            pl.resize = Some(PaneResize {
                                press: panes::Point {
                                    x: pl.position.x + x,
                                    y: pl.position.y + y,
                                },
                                width: pl.width,
                                height: pl.height,
                            });
                            pl.drag = None;
                            pl.title_last_click = None;
                        }
                    }
                    // Title-bar and dead-chrome presses both arm a pane drag; only the title bar
                    // takes part in the double-click shade toggle, and the toggle is deferred to
                    // the release so a quick click-then-drag still drags.
                    region @ (pledit::Region::TitleBar | pledit::Region::Frame) => {
                        if let Some(pl) = &mut self.playlist {
                            pl.drag = Some(PaneDrag {
                                press: panes::Point {
                                    x: pl.position.x + x,
                                    y: pl.position.y + y,
                                },
                                origin: pl.position,
                                moved: false,
                            });
                            pl.resize = None;
                            if region == pledit::Region::TitleBar {
                                let now = Instant::now();
                                let double = pl
                                    .title_last_click
                                    .is_some_and(|at| now.duration_since(at) < DOUBLE_CLICK);
                                if double {
                                    pl.title_last_click = None;
                                    pl.shade_on_release = true;
                                } else {
                                    pl.title_last_click = Some(now);
                                }
                            } else {
                                pl.title_last_click = None;
                            }
                        }
                    }
                    pledit::Region::BottomMenu(button) => {
                        self.playlist_state.pressed_menu = Some(button);
                        if let Some(pl) = &mut self.playlist {
                            pl.drag = None;
                            pl.resize = None;
                            pl.title_last_click = None;
                        }
                        self.redraw_playlist();
                    }
                    pledit::Region::Scrollbar => {
                        if let Some(pl) = &mut self.playlist {
                            pl.scrollbar_drag = true;
                            pl.drag = None;
                            pl.resize = None;
                            pl.title_last_click = None;
                        }
                        self.playlist_state.scrollbar_pressed = true;
                        self.playlist_state.set_scroll_from_y(y, width, height);
                        self.redraw_playlist();
                    }
                    pledit::Region::MiniTime => {
                        // The playlist's mini clock toggles elapsed/remaining, like the main one.
                        let display = self.state.time_display.toggled();
                        self.set_time_display(display);
                    }
                    pledit::Region::MiniTransport(t) => {
                        // The baked mini transport row drives the same commands as the main
                        // buttons; like the shade strip, the art has no pressed state.
                        (self.on_command)(hit::Command::Transport(t));
                    }
                    pledit::Region::Body => self.playlist_press_row(x, y),
                    pledit::Region::None => {}
                }
            }
            PointerEventKind::Axis { vertical, .. } => {
                // The 14px strip has no list to scroll.
                if self.playlist_state.shade {
                    return;
                }
                // Mouse wheel (or trackpad) over the list scrolls it. A mouse reports discrete
                // notches; a trackpad a continuous pixel delta. Positive scrolls toward the end.
                let Some(ph) = self.playlist.as_ref().map(|pl| pl.height) else {
                    return;
                };
                let tracks = if vertical.discrete != 0 {
                    vertical.discrete as f32 * WHEEL_TRACKS_PER_NOTCH
                } else {
                    vertical.absolute as f32 / xubamp_skin::sprites::PLEDIT_ROW_H as f32
                };
                if tracks != 0.0 {
                    self.playlist_state.scroll_by_tracks(tracks, ph);
                    self.redraw_playlist();
                }
            }
            PointerEventKind::Motion { .. } => {
                // A scrollbar-thumb drag maps the pointer y to the scroll position and consumes the
                // motion, so it never also drags the window or hovers a row.
                if let Some((true, width, height)) = self
                    .playlist
                    .as_ref()
                    .map(|pl| (pl.scrollbar_drag, pl.width, pl.height))
                {
                    self.playlist_state.set_scroll_from_y(y, width, height);
                    self.redraw_playlist();
                    return;
                }
                // A row drag reorders the selected tracks one position per row of pointer travel,
                // echoed locally and replayed onto the player. It consumes the motion so it never
                // also drags the pane or flips hover cursors.
                if let Some(mut drag) = self.playlist.as_ref().and_then(|pl| pl.row_drag) {
                    let proposed =
                        (y - drag.press_y).div_euclid(xubamp_skin::sprites::PLEDIT_ROW_H);
                    if proposed != drag.applied {
                        let delta = proposed - drag.applied;
                        drag.applied = proposed;
                        if let Some(pl) = &mut self.playlist {
                            pl.row_drag = Some(drag);
                        }
                        if let Some(order) = self.playlist_state.move_selected_by(delta) {
                            // A drag is not a click: releasing after a move must not make the
                            // next press count as a double-click play.
                            self.last_click = None;
                            self.request_playlist(PlaylistRequest::Reorder(order));
                            self.redraw_playlist();
                        }
                    }
                    return;
                }
                let drag_snapshot = self
                    .playlist
                    .as_ref()
                    .and_then(|pl| pl.drag.map(|drag| (drag, pl.position, pl.width, pl.height)));
                if let Some((mut drag, current, width, height)) = drag_snapshot {
                    let pointer = panes::Point {
                        x: current.x + x,
                        y: current.y + y,
                    };
                    let dx = pointer.x - drag.press.x;
                    let dy = pointer.y - drag.press.y;
                    let step_x = drag.origin.x + dx - current.x;
                    let step_y = drag.origin.y + dy - current.y;
                    if !pane_drag_step_ok(step_x, step_y) {
                        return;
                    }
                    if drag.moved || hit::exceeds_move_threshold(dx, dy) {
                        drag.moved = true;
                        let proposed = panes::Rect {
                            x: drag.origin.x + dx,
                            y: drag.origin.y + dy,
                            width,
                            height,
                        };
                        let mut stationary = vec![self.main_rect()];
                        if self.equalizer.is_some() {
                            stationary.push(self.equalizer_rect());
                        }
                        let position = panes::snap_to_many(proposed, &stationary);
                        self.pl_position = position;
                        if let Some(pl) = &mut self.playlist {
                            pl.position = position;
                            pl.drag = Some(drag);
                            pl.title_last_click = None;
                            pl.shade_on_release = false;
                            pl.subsurface.set_position(position.x, position.y);
                        }
                        // Subsurface positions are latched by a parent commit.
                        self.window.wl_surface().commit();
                    }
                    return;
                }

                let resize_snapshot = self.playlist.as_ref().and_then(|pl| {
                    pl.resize
                        .map(|resize| (resize, pl.position, pl.width, pl.height))
                });
                if let Some((resize, position, _, _)) = resize_snapshot {
                    let pointer = panes::Point {
                        x: position.x + x,
                        y: position.y + y,
                    };
                    let requested_w = resize.width + pointer.x - resize.press.x;
                    let requested_h = resize.height + pointer.y - resize.press.y;
                    let ((width, height), expanded) = playlist_configured_size(
                        self.playlist_state.shade,
                        self.pl_size,
                        (Some(requested_w), Some(requested_h)),
                    );
                    self.pl_size = expanded;
                    if let Some(pl) = &mut self.playlist {
                        pl.width = width;
                        pl.height = height;
                    }
                    self.redraw_playlist();
                    return;
                }

                let over_grip = self.playlist.as_ref().is_some_and(|pl| {
                    pledit::region_at(&self.playlist_state, pl.width, pl.height, x, y)
                        == pledit::Region::Resize
                });
                if self
                    .playlist
                    .as_ref()
                    .is_some_and(|pl| pl.grip_hover != over_grip)
                {
                    if let Some(pointer) = &self.pointer {
                        let icon = if over_grip {
                            if self.playlist_state.shade {
                                CursorIcon::EwResize
                            } else {
                                CursorIcon::SeResize
                            }
                        } else {
                            CursorIcon::Default
                        };
                        let _ = pointer.set_cursor(conn, icon);
                    }
                    if let Some(pl) = &mut self.playlist {
                        pl.grip_hover = over_grip;
                    }
                }
            }
            PointerEventKind::Release { button, .. } if *button == BTN_LEFT => {
                let mut toggle_shade = false;
                if let Some(pl) = &mut self.playlist {
                    pl.drag = None;
                    pl.resize = None;
                    pl.scrollbar_drag = false;
                    pl.row_drag = None;
                    // A release that completed a title-bar double-click (without becoming a drag)
                    // toggles the shade strip now.
                    toggle_shade = std::mem::take(&mut pl.shade_on_release);
                }
                if std::mem::take(&mut self.playlist_state.scrollbar_pressed) {
                    self.redraw_playlist();
                }
                if toggle_shade {
                    self.toggle_playlist_shade();
                    return;
                }
                if let Some(pressed) = self.playlist_state.pressed_menu {
                    self.playlist_state.pressed_menu = None;
                    let fired = self.playlist.as_ref().is_some_and(|pl| {
                        pledit::region_at(&self.playlist_state, pl.width, pl.height, x, y)
                            == pledit::Region::BottomMenu(pressed)
                    });
                    if fired {
                        self.open_playlist_menu(pressed);
                    } else {
                        self.redraw_playlist();
                    }
                    return;
                }
                let Some(pressed) = self.playlist_state.pressed_title.take() else {
                    return;
                };
                let fired = self.playlist.as_ref().is_some_and(|pl| {
                    pledit::region_at(&self.playlist_state, pl.width, pl.height, x, y)
                        == pledit::Region::TitleButton(pressed)
                });
                if !fired {
                    self.redraw_playlist();
                    return;
                }
                match pressed {
                    pledit::TitleButton::Shade => self.toggle_playlist_shade(),
                    pledit::TitleButton::Close => {
                        self.restore_playlist_gesture_origin();
                        self.close_playlist();
                    }
                }
            }
            PointerEventKind::Leave { .. } => {
                let menu_keeps_pressed = self
                    .popup_menu
                    .as_ref()
                    .is_some_and(|popup| matches!(popup.owner, PopupOwner::PlaylistMenu(_)));
                let menu_cleared = !menu_keeps_pressed
                    && std::mem::take(&mut self.playlist_state.pressed_menu).is_some();
                let redraw = self.playlist_state.pressed_title.take().is_some() || menu_cleared;
                if let Some(pl) = &mut self.playlist {
                    pl.grip_hover = false;
                    // During the implicit button grab, moving the subsurface may cause an enter or
                    // leave transition. Keep the active drag/resize alive until button release.
                    if pl.drag.is_none() && pl.resize.is_none() {
                        pl.title_last_click = None;
                        pl.shade_on_release = false;
                    }
                }
                if redraw {
                    self.redraw_playlist();
                }
            }
            _ => {}
        }
    }

    /// Handle a left-press in the playlist list body (below the title bar, not on the grip): select
    /// the clicked row honoring Ctrl/Shift, clear the selection on an empty-area click, and play the
    /// row on a double-click.
    fn playlist_press_row(&mut self, x: i32, y: i32) {
        let Some((pw, ph)) = self.playlist.as_ref().map(|pl| (pl.width, pl.height)) else {
            return;
        };
        // The right edge is the scrollbar column (its thumb is handled as Region::Scrollbar before
        // we get here); ignore any remaining right-edge presses so they neither select nor clear.
        if x >= pw - xubamp_skin::sprites::PLEDIT_RIGHT_TILE.w {
            return;
        }
        match self.playlist_state.row_at(x, y, ph) {
            Some(i) => {
                if self.mod_shift {
                    self.playlist_state.shift_select(i);
                } else if self.mod_ctrl {
                    self.playlist_state.ctrl_select(i);
                } else {
                    self.playlist_state.click_select(i);
                }
                // Any row press arms a potential drag-to-reorder; motion across row boundaries
                // moves the selection, a plain release leaves this unused.
                if let Some(pl) = &mut self.playlist {
                    pl.row_drag = Some(RowDrag {
                        press_y: y,
                        applied: 0,
                    });
                }
                // A second click on the same row within the double-click window plays it.
                let now = Instant::now();
                let double = self
                    .last_click
                    .is_some_and(|(row, at)| row == i && now.duration_since(at) < DOUBLE_CLICK);
                if double {
                    (self.on_command)(hit::Command::PlayIndex(i));
                    self.last_click = None;
                } else {
                    self.last_click = Some((i, now));
                }
                self.redraw_playlist();
            }
            None => {
                // A click in the empty area below the last track clears the selection.
                self.last_click = None;
                if !self.playlist_state.selected.is_empty() {
                    self.playlist_state.clear_selection();
                    self.redraw_playlist();
                }
            }
        }
    }

    /// Open (or retarget) the classic file-info box for a track. Reopening with another track
    /// simply reloads the form.
    fn open_file_info(&mut self, query: FileInfoQuery) {
        let Some(data) = (self.file_info_source)(query) else {
            return;
        };
        self.file_info_state = fileinfo::FileInfoState::new(data);
        if self.file_info_win.is_some() {
            self.redraw_file_info();
            return;
        }
        let (width, height) = (fileinfo::FILEINFO_W, fileinfo::FILEINFO_H);
        let fb = fileinfo::compose(
            &self.file_info_state,
            self.ui_font.as_ref(),
            &self.ui_palette,
            width,
            height,
        );
        let surface = self.compositor.create_surface(&self.qh);
        let window =
            self.xdg_shell
                .create_window(surface, WindowDecorations::RequestClient, &self.qh);
        window.set_title("xubamp file info");
        window.set_app_id("xubamp");
        window.set_min_size(Some((width as u32, height as u32)));
        window.set_max_size(Some((width as u32, height as u32)));
        window.commit();
        let pool = SlotPool::new(width as usize * height as usize * 4, &self.shm)
            .expect("file-info pool");
        self.file_info_win = Some(FileInfoWin {
            window,
            pool,
            fb,
            configured: false,
            armed_move: None,
        });
    }

    fn close_file_info(&mut self) {
        self.file_info_win = None;
        #[cfg(feature = "keyboard")]
        {
            self.file_info_keyboard_focus = false;
        }
    }

    fn redraw_file_info(&mut self) {
        let configured = self
            .file_info_win
            .as_ref()
            .is_some_and(|window| window.configured);
        if !configured {
            return;
        }
        let fb = fileinfo::compose(
            &self.file_info_state,
            self.ui_font.as_ref(),
            &self.ui_palette,
            fileinfo::FILEINFO_W,
            fileinfo::FILEINFO_H,
        );
        let window = self.file_info_win.as_mut().unwrap();
        window.fb = fb;
        window.present();
    }

    /// Carry out a file-info interaction outcome: redraw, close, or write the tag. A successful
    /// save dismisses the box (the playlist rows and marquee re-probe the file on the next tick);
    /// a failed one stays open with the error on the status line.
    fn apply_file_info(&mut self, outcome: fileinfo::Outcome) {
        if outcome.save {
            let request = self.file_info_state.save_request();
            let result = (self.on_file_info_save)(&request);
            if self.file_info_state.save_result(result) {
                self.close_file_info();
                return;
            }
        }
        if outcome.close {
            self.close_file_info();
            return;
        }
        if outcome.redraw || outcome.save {
            self.redraw_file_info();
        }
    }

    fn file_info_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        match *kind {
            PointerEventKind::Enter { .. } => {
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, serial, .. } if button == BTN_LEFT => {
                let outcome = self.file_info_state.press(
                    x,
                    y,
                    fileinfo::FILEINFO_W,
                    fileinfo::FILEINFO_H,
                );
                if outcome.start_move {
                    if let Some(window) = &mut self.file_info_win {
                        window.armed_move = Some((x, y, serial));
                    }
                }
                self.apply_file_info(outcome);
            }
            PointerEventKind::Motion { .. } => {
                let armed = self
                    .file_info_win
                    .as_ref()
                    .and_then(|window| window.armed_move);
                if let Some((press_x, press_y, serial)) = armed {
                    if hit::exceeds_move_threshold(x - press_x, y - press_y) {
                        if let (Some(seat), Some(window)) =
                            (self.seat.as_ref(), self.file_info_win.as_mut())
                        {
                            window.window.move_(seat, serial);
                            window.armed_move = None;
                        }
                    }
                }
            }
            PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                if let Some(window) = &mut self.file_info_win {
                    window.armed_move = None;
                }
            }
            PointerEventKind::Leave { .. } => {
                if let Some(window) = &mut self.file_info_win {
                    window.armed_move = None;
                }
            }
            _ => {}
        }
    }

    fn open_preferences(&mut self) {
        if self.preferences_win.is_some() {
            return;
        }
        self.preferences_state.model.display_time = match self.state.time_display {
            hit::TimeDisplay::Elapsed => preferences::TimeDisplay::Elapsed,
            hit::TimeDisplay::Remaining => preferences::TimeDisplay::Remaining,
        };
        self.preferences_state.model.display_scroll_title = self.state.scroll_title;
        self.preferences_state.model.visualization_mode = match self.state.vis.mode {
            VisMode::Bars => preferences::VisualizationMode::Spectrum,
            VisMode::Oscilloscope => preferences::VisualizationMode::Oscilloscope,
            VisMode::Off => preferences::VisualizationMode::Off,
        };
        self.preferences_state.model.visualization_show_peaks = self.state.vis.show_peaks;
        let (width, height) = (preferences::PREFERENCES_W, preferences::PREFERENCES_H);
        let fb = preferences::compose(&self.preferences_state, width, height, &self.prefs_theme());
        let surface = self.compositor.create_surface(&self.qh);
        let window =
            self.xdg_shell
                .create_window(surface, WindowDecorations::RequestClient, &self.qh);
        window.set_title("xubamp preferences");
        window.set_app_id("xubamp");
        window.set_min_size(Some((width as u32, height as u32)));
        window.commit();
        let pool = SlotPool::new(width as usize * height as usize * 4, &self.shm)
            .expect("preferences pool");
        self.preferences_win = Some(PreferencesWin {
            window,
            pool,
            fb,
            configured: false,
            width,
            height,
            armed_move: None,
        });
    }

    fn close_preferences(&mut self) {
        self.preferences_state.pointer_leave();
        self.preferences_win = None;
        #[cfg(feature = "keyboard")]
        {
            self.preferences_keyboard_focus = false;
        }
    }

    fn redraw_preferences(&mut self) {
        let Some((width, height, configured)) = self
            .preferences_win
            .as_ref()
            .map(|window| (window.width, window.height, window.configured))
        else {
            return;
        };
        if !configured {
            return;
        }
        let fb = preferences::compose(&self.preferences_state, width, height, &self.prefs_theme());
        let window = self.preferences_win.as_mut().unwrap();
        window.fb = fb;
        window.present();
    }

    fn apply_preferences(&mut self, outcome: preferences::Outcome) {
        match outcome {
            preferences::Outcome::Unchanged => {}
            preferences::Outcome::Redraw => self.redraw_preferences(),
            preferences::Outcome::Close => self.close_preferences(),
            preferences::Outcome::Command(command) => {
                match command {
                    preferences::Command::SetDisplayTime(display) => {
                        let display = match display {
                            preferences::TimeDisplay::Elapsed => hit::TimeDisplay::Elapsed,
                            preferences::TimeDisplay::Remaining => hit::TimeDisplay::Remaining,
                        };
                        self.set_time_display(display);
                        (self.on_preferences)(preferences::Command::SetDisplayTime(
                            self.preferences_state.model.display_time,
                        ));
                    }
                    preferences::Command::SetVisualizationMode(mode) => {
                        self.state.vis.mode = match mode {
                            preferences::VisualizationMode::Spectrum => VisMode::Bars,
                            preferences::VisualizationMode::Oscilloscope => {
                                VisMode::Oscilloscope
                            }
                            preferences::VisualizationMode::Off => VisMode::Off,
                        };
                        self.redraw();
                        (self.on_preferences)(preferences::Command::SetVisualizationMode(mode));
                    }
                    preferences::Command::SetVisualizationShowPeaks(show) => {
                        self.state.vis.show_peaks = show;
                        self.redraw();
                        (self.on_preferences)(
                            preferences::Command::SetVisualizationShowPeaks(show),
                        );
                    }
                    preferences::Command::SetDisplayScrollTitle(enabled) => {
                        if self.state.set_scroll_title(enabled) {
                            self.redraw();
                        }
                        (self.on_preferences)(preferences::Command::SetDisplayScrollTitle(
                            enabled,
                        ));
                    }
                    preferences::Command::SetDisplayDoubleSize(on) => {
                        self.set_double_size(on);
                        (self.on_preferences)(preferences::Command::SetDisplayDoubleSize(on));
                    }
                    preferences::Command::SetDisplayClutterbar(on) => {
                        self.state.show_clutterbar = on;
                        self.redraw();
                        (self.on_preferences)(preferences::Command::SetDisplayClutterbar(on));
                    }
                    preferences::Command::SetSnapPx(px) => {
                        panes::set_snap_px(i32::from(px));
                        (self.on_preferences)(preferences::Command::SetSnapPx(px));
                    }
                    preferences::Command::SetAnalyzerStyle(style) => {
                        self.state.vis.analyzer_style = style;
                        self.redraw();
                        (self.on_preferences)(preferences::Command::SetAnalyzerStyle(style));
                    }
                    preferences::Command::SetBandWidth(width) => {
                        self.state.vis.band_width = width;
                        self.redraw();
                        (self.on_preferences)(preferences::Command::SetBandWidth(width));
                    }
                    preferences::Command::SetOscilloscopeStyle(style) => {
                        self.state.vis.osc_style = style;
                        self.redraw();
                        (self.on_preferences)(preferences::Command::SetOscilloscopeStyle(style));
                    }
                    preferences::Command::SetBarFalloff(speed) => {
                        self.state.vis.bar_falloff = speed;
                        (self.on_preferences)(preferences::Command::SetBarFalloff(speed));
                    }
                    preferences::Command::SetPeakFalloff(speed) => {
                        self.state.vis.peak_falloff = speed;
                        (self.on_preferences)(preferences::Command::SetPeakFalloff(speed));
                    }
                    preferences::Command::SetRefreshRate(speed) => {
                        self.state.vis.refresh_rate = speed;
                        (self.on_preferences)(preferences::Command::SetRefreshRate(speed));
                    }
                    preferences::Command::ChooseSkinFile => {
                        (self.on_menu)(MenuRequest::Action(menu::ClassicMenuAction::LoadSkin));
                    }
                    preferences::Command::ChooseLibraryDirectory => {
                        (self.on_menu)(MenuRequest::Action(
                            menu::ClassicMenuAction::LibraryAddDirectory,
                        ));
                    }
                    preferences::Command::SetSkinPath(None) => {
                        self.replace_skin(default_skin());
                        (self.on_preferences)(preferences::Command::SetSkinPath(None));
                    }
                    command => (self.on_preferences)(command),
                }
                self.redraw_preferences();
            }
        }
    }

    fn preferences_pointer(
        &mut self,
        conn: &Connection,
        kind: &PointerEventKind,
        x: i32,
        y: i32,
    ) {
        let Some((width, height)) = self
            .preferences_win
            .as_ref()
            .map(|window| (window.width, window.height))
        else {
            return;
        };
        match *kind {
            PointerEventKind::Enter { .. } => {
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, serial, .. } if button == BTN_LEFT => {
                if y < preferences::PREFERENCES_TITLE_H {
                    if let Some(window) = &mut self.preferences_win {
                        window.armed_move = Some((x, y, serial));
                    }
                } else {
                    let outcome = self.preferences_state.pointer_press(x, y, width, height);
                    self.apply_preferences(outcome);
                }
            }
            PointerEventKind::Motion { .. } => {
                let armed = self
                    .preferences_win
                    .as_ref()
                    .and_then(|window| window.armed_move);
                if let Some((press_x, press_y, serial)) = armed {
                    if hit::exceeds_move_threshold(x - press_x, y - press_y) {
                        if let (Some(seat), Some(window)) =
                            (self.seat.as_ref(), self.preferences_win.as_mut())
                        {
                            window.window.move_(seat, serial);
                            window.armed_move = None;
                        }
                    }
                } else {
                    let outcome = self.preferences_state.pointer_motion(x, width, height);
                    self.apply_preferences(outcome);
                }
            }
            PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                if let Some(window) = &mut self.preferences_win {
                    window.armed_move = None;
                }
                let outcome = self
                    .preferences_state
                    .pointer_release(x, y, width, height);
                self.apply_preferences(outcome);
            }
            PointerEventKind::Leave { .. } => {
                if let Some(window) = &mut self.preferences_win {
                    window.armed_move = None;
                }
                let outcome = self.preferences_state.pointer_leave();
                self.apply_preferences(outcome);
            }
            _ => {}
        }
    }

    /// Open the jump-to-file dialog (a standalone window) unless already open, filtered over the
    /// current track list with a fresh empty query. Only reachable via the `J` key.
    #[cfg(feature = "keyboard")]
    fn open_jump(&mut self) {
        if self.jump_win.is_some() {
            return;
        }
        self.jump_state = jump::JumpState {
            rows: (self.playlist_source)().rows,
            ..Default::default()
        };
        let (w, h) = (jump::JUMP_W, jump::JUMP_H);
        let fb = jump::compose(&self.jump_state, w, h, &self.jump_theme());
        let surface = self.compositor.create_surface(&self.qh);
        let window =
            self.xdg_shell
                .create_window(surface, WindowDecorations::RequestClient, &self.qh);
        window.set_title("xubamp jump to file");
        window.set_app_id("xubamp");
        // Fixed size for now (the classic dialog is resizable; that can follow).
        window.set_min_size(Some((w as u32, h as u32)));
        window.set_max_size(Some((w as u32, h as u32)));
        window.commit();
        let pool = SlotPool::new(w as usize * h as usize * 4, &self.shm).expect("jump pool");
        self.jump_win = Some(JumpWin {
            window,
            pool,
            fb,
            configured: false,
            width: w,
            height: h,
            armed_move: None,
            last_click: None,
        });
    }

    fn close_jump(&mut self) {
        self.jump_win = None;
    }

    #[cfg(feature = "keyboard")]
    fn toggle_jump(&mut self) {
        if self.jump_win.is_some() {
            self.close_jump();
        } else {
            self.open_jump();
        }
    }

    /// Play the currently-highlighted match (if any) and close the dialog.
    fn jump_confirm(&mut self) {
        if let Some(i) = self.jump_state.selected_track() {
            (self.on_command)(hit::Command::PlayIndex(i));
        }
        self.close_jump();
    }

    /// Recompose and present the jump dialog from `jump_state`, if open and mapped.
    fn redraw_jump(&mut self) {
        let Some((w, h)) = self
            .jump_win
            .as_ref()
            .filter(|j| j.configured)
            .map(|j| (j.width, j.height))
        else {
            return;
        };
        let fb = jump::compose(&self.jump_state, w, h, &self.jump_theme());
        let j = self.jump_win.as_mut().unwrap();
        j.fb = fb;
        j.present();
    }

    /// Pointer handling for the jump dialog: title-bar drag, result-row select + double-click-play,
    /// and the Jump/Close buttons.
    fn jump_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        match kind {
            PointerEventKind::Enter { .. } => {
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, serial, .. } if *button == BTN_LEFT => {
                // Title-bar band: arm a compositor move.
                if y < jump::JUMP_TITLE_H {
                    if let Some(j) = &mut self.jump_win {
                        j.armed_move = Some((x, y, *serial));
                    }
                    return;
                }
                let Some((w, h)) = self.jump_win.as_ref().map(|j| (j.width, j.height)) else {
                    return;
                };
                // Bottom buttons.
                if let Some(btn) = self.jump_state.button_at(x, y, w, h) {
                    match btn {
                        jump::JumpButton::Jump => self.jump_confirm(),
                        jump::JumpButton::Close => self.close_jump(),
                    }
                    return;
                }
                // A result row: select it; a double-click on the same row plays it.
                if let Some(pos) = self.jump_state.row_at(x, y, h) {
                    self.jump_state.selected = pos;
                    let now = Instant::now();
                    let double = self
                        .jump_win
                        .as_ref()
                        .and_then(|j| j.last_click)
                        .is_some_and(|(p, at)| p == pos && now.duration_since(at) < DOUBLE_CLICK);
                    if double {
                        self.jump_confirm();
                    } else {
                        if let Some(j) = &mut self.jump_win {
                            j.last_click = Some((pos, now));
                        }
                        self.redraw_jump();
                    }
                }
            }
            PointerEventKind::Motion { .. } => {
                let start = self
                    .jump_win
                    .as_ref()
                    .and_then(|j| j.armed_move)
                    .filter(|&(px, py, _)| hit::exceeds_move_threshold(x - px, y - py));
                if let Some((_, _, serial)) = start {
                    if let (Some(seat), Some(j)) = (self.seat.clone(), self.jump_win.as_mut()) {
                        j.window.move_(&seat, serial);
                        j.armed_move = None;
                    }
                }
            }
            PointerEventKind::Release { button, .. } if *button == BTN_LEFT => {
                if let Some(j) = &mut self.jump_win {
                    j.armed_move = None;
                }
            }
            PointerEventKind::Axis { vertical, .. } => {
                // Wheel or trackpad over the dialog scrolls the result list, selection
                // untouched, like the playlist. Positive scrolls toward the end.
                let Some(h) = self.jump_win.as_ref().map(|j| j.height) else {
                    return;
                };
                let rows = if vertical.discrete != 0 {
                    vertical.discrete as f32 * WHEEL_TRACKS_PER_NOTCH
                } else {
                    vertical.absolute as f32 / jump::ROW_H as f32
                };
                if rows != 0.0 {
                    self.jump_state.scroll_by_rows(rows, h);
                    self.redraw_jump();
                }
            }
            PointerEventKind::Leave { .. } => {
                if let Some(j) = &mut self.jump_win {
                    j.armed_move = None;
                }
            }
            _ => {}
        }
    }
}

fn external_tick_delay(base: Duration, pending: bool) -> Duration {
    if pending {
        base.min(MARQUEE_TICK)
    } else {
        base
    }
}

impl PlaylistWin {
    fn present(&mut self) {
        present_frame(&mut self.pool, &self.fb, &self.surface, 1, "playlist");
    }
}

impl EqualizerWin {
    fn present(&mut self, scale: u32) {
        present_frame(&mut self.pool, &self.fb, &self.surface, scale, "equalizer");
    }
}

impl PopupMenuWin {
    fn present(&mut self) {
        present_frame(&mut self.pool, &self.fb, &self.surface, 1, "popup menu");
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        // The visualizer is timer-paced (see `tick`), so frame callbacks are unused: pacing off
        // compositor callbacks stalled whenever the compositor throttled or dropped one.
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        // Closing the main window quits; standalone dialogs close independently. Child panes close
        // through their own rendered buttons and never receive xdg close requests.
        if *window == self.window {
            self.exit = true;
        } else if self.jump_win.as_ref().is_some_and(|j| *window == j.window) {
            self.close_jump();
        } else if self
            .preferences_win
            .as_ref()
            .is_some_and(|preferences| *window == preferences.window)
        {
            self.close_preferences();
        } else if self
            .file_info_win
            .as_ref()
            .is_some_and(|info| *window == info.window)
        {
            self.close_file_info();
        }
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if *window == self.window {
            let first_configure = !self.configured;
            self.configured = true;
            // Initial configure maps the surface. Later configures reassert the framebuffer that
            // matches current shade state; toggles already attach it immediately.
            self.redraw();
            if first_configure {
                let open_equalizer = std::mem::take(&mut self.pending_equalizer_open);
                let open_playlist = std::mem::take(&mut self.pending_playlist_open);
                if open_equalizer {
                    self.open_equalizer();
                }
                if open_playlist {
                    self.open_playlist();
                }
            }
        } else if self.jump_win.as_ref().is_some_and(|j| *window == j.window) {
            if let Some(j) = &mut self.jump_win {
                j.configured = true;
            }
            self.redraw_jump();
        } else if self
            .preferences_win
            .as_ref()
            .is_some_and(|preferences| *window == preferences.window)
        {
            if let Some(preferences) = &mut self.preferences_win {
                preferences.width = configure
                    .new_size
                    .0
                    .map_or(preferences.width, |width| width.get() as i32)
                    .max(preferences::PREFERENCES_W);
                preferences.height = configure
                    .new_size
                    .1
                    .map_or(preferences.height, |height| height.get() as i32)
                    .max(preferences::PREFERENCES_H);
                preferences.configured = true;
            }
            self.redraw_preferences();
        } else if self
            .file_info_win
            .as_ref()
            .is_some_and(|info| *window == info.window)
        {
            if let Some(info) = &mut self.file_info_win {
                info.configured = true;
            }
            self.redraw_file_info();
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            // A themed pointer, so we can set a normal arrow cursor on enter (without it the window
            // inherits whatever cursor was last active, often an I-beam). It needs its own cursor
            // surface, and uses the cursor-shape protocol when the compositor supports it (Mutter
            // does), else the system XCURSOR theme.
            let cursor_surface = self.compositor.create_surface(qh);
            let pointer = self
                .seat_state
                .get_pointer_with_theme(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::System,
                )
                .expect("failed to create pointer");
            self.pointer = Some(pointer);
            // Drag-and-drop rides the pointer, so the data device is created alongside it.
            if let Some(manager) = &self.data_device_manager {
                self.data_device = Some(manager.get_data_device(qh, &seat));
            }
            // Clone so the keyboard branch below can still take `seat`; only one capability arrives
            // per call, but both branches reference `seat`, so the pointer branch must not move it.
            self.seat = Some(seat.clone());
        }
        #[cfg(feature = "keyboard")]
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            // Create the keyboard WITH repeat: SCTK arms a calloop timer on our loop and re-invokes
            // this callback for each auto-repeat, which we route to the same handler as a real press
            // (flagged `is_repeat` so only seek/volume ramp, never the transport keys).
            let loop_handle = self.loop_handle.clone();
            let keyboard = self
                .seat_state
                .get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    loop_handle,
                    Box::new(
                        |app: &mut App, _kbd: &wl_keyboard::WlKeyboard, event: KeyEvent| {
                            app.on_key(&event, true);
                        },
                    ),
                )
                .expect("failed to create keyboard");
            self.keyboard = Some(keyboard);
            self.seat = Some(seat);
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            if let Some(pointer) = self.pointer.take() {
                pointer.pointer().release();
            }
            // Dropping the DataDevice releases it; without a pointer nothing can be dragged in.
            self.data_device = None;
            self.dnd_on_playlist = false;
            self.seat = None;
        }
        #[cfg(feature = "keyboard")]
        if capability == Capability::Keyboard {
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.release();
            }
            // SCTK cancels any in-flight repeat timer on release; drop focus so nothing lingers.
            self.keyboard_focus = false;
            self.preferences_keyboard_focus = false;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

/// Files dragged from a file manager onto the playlist pane are appended to the list. Only that
/// pane takes a drop: rejecting the offer everywhere else is what makes the compositor draw the
/// no-drop cursor over the main and equalizer windows, so the target is visible while dragging.
impl DataDeviceHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        surface: &wl_surface::WlSurface,
    ) {
        let Some(offer) = drag_offer(data_device) else {
            return;
        };
        let has_uris = offer.with_mime_types(|types| types.iter().any(|t| t == URI_LIST_MIME));
        self.answer_drag(&offer, has_uris && self.over_playlist(surface, x, y));
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        // Crossing between panes only produces enter/leave when the compositor tracks the drag per
        // subsurface. When it reports the whole toplevel instead, motion is the only place the
        // pointer entering or leaving the pane's rectangle shows up.
        let Some(offer) = drag_offer(data_device) else {
            return;
        };
        let has_uris = offer.with_mime_types(|types| types.iter().any(|t| t == URI_LIST_MIME));
        let accept = has_uris && self.over_playlist(&offer.surface, x, y);
        if accept != self.dnd_on_playlist {
            self.answer_drag(&offer, accept);
        }
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.dnd_on_playlist = false;
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        // Clipboard offers: nothing in the player pastes.
    }

    fn drop_performed(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        if !std::mem::take(&mut self.dnd_on_playlist) {
            return;
        }
        let Some(offer) = drag_offer(data_device) else {
            return;
        };
        let Ok(pipe) = offer.receive(URI_LIST_MIME.to_owned()) else {
            finish_offer(&offer);
            return;
        };
        // The source only writes once our receive request reaches it, and the calloop Wayland
        // source flushes at the end of a dispatch, not mid-handler.
        let _ = conn.flush();
        let transfer = offer.clone();
        let mut payload = Vec::new();
        let inserted = self
            .loop_handle
            .insert_source(pipe, move |_, file, app: &mut App| {
                // The pipe is registered level-triggered and read only when poll says it is ready,
                // so one read per wake-up never blocks the loop. `&File` reads without needing the
                // mutable borrow calloop deliberately makes unsafe.
                use std::io::Read;
                let mut chunk = [0u8; 4096];
                let mut source: &std::fs::File = file;
                match source.read(&mut chunk) {
                    Ok(0) => {
                        app.add_dropped_files(&payload);
                        finish_offer(&transfer);
                        PostAction::Remove
                    }
                    Ok(read) => {
                        if payload.len() + read > URI_LIST_MAX_BYTES {
                            eprintln!("xubamp: dropped payload too large, ignoring");
                            finish_offer(&transfer);
                            return PostAction::Remove;
                        }
                        payload.extend_from_slice(&chunk[..read]);
                        PostAction::Continue
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                        PostAction::Continue
                    }
                    Err(error) => {
                        eprintln!("xubamp: cannot read the dropped file list: {error}");
                        finish_offer(&transfer);
                        PostAction::Remove
                    }
                }
            })
            .is_ok();
        if !inserted {
            finish_offer(&offer);
        }
    }
}

/// The action negotiation is settled once, on enter: the playlist only ever copies.
impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

/// The player never starts a drag, so it never owns a data source. These arrive only for a source
/// we created; the delegate needs the impl to exist.
impl DataSourceHandler for App {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: String,
        _: WritePipe,
    ) {
    }
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

impl App {
    /// Whether a drag at surface-local (`x`, `y`) is over the playlist pane. The obvious case is
    /// the pane's own surface under the drag. A compositor that tracks the drag against the whole
    /// toplevel instead reports the parent, and since all three panes are laid out in the parent's
    /// coordinate space, the pane's rectangle answers it there.
    fn over_playlist(&self, surface: &wl_surface::WlSurface, x: f64, y: f64) -> bool {
        let Some(pl) = self.playlist.as_ref() else {
            return false;
        };
        if *surface == pl.surface {
            return true;
        }
        *surface == *self.window.wl_surface()
            && panes::Rect::at(pl.position, pl.width, pl.height).contains(x as i32, y as i32)
    }

    /// Accept or reject the hovering drag, remembering the answer for the drop. Accepting is also
    /// what makes the compositor show a copy cursor over the playlist and a no-drop cursor
    /// everywhere else, so the target is visible while dragging.
    fn answer_drag(&mut self, offer: &DragOffer, accept: bool) {
        self.dnd_on_playlist = accept;
        if accept {
            offer.set_actions(DndAction::Copy, DndAction::Copy);
            offer.accept_mime_type(offer.serial, Some(URI_LIST_MIME.to_owned()));
        } else {
            offer.accept_mime_type(offer.serial, None);
        }
    }
}

/// The drag offer a data device is currently carrying, if any.
fn drag_offer(data_device: &WlDataDevice) -> Option<DragOffer> {
    data_device.data::<DataDeviceData>()?.drag_offer()
}

/// Tell the source the transfer is done and release the offer. A dropped offer is ours to destroy
/// (SCTK leaves it alone precisely so the transfer can outlive the drag).
fn finish_offer(offer: &DragOffer) {
    offer.finish();
    offer.destroy();
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            // Raw surface coordinates: subsurface positioning (menu anchors, pane drags) works in
            // this space. Skin hit-testing divides by the window's scale in double-size mode.
            let (x, y) = (event.position.0 as i32, event.position.1 as i32);
            let on_main = event.surface == *self.window.wl_surface();
            let on_popup = !on_main
                && self
                    .popup_menu
                    .as_ref()
                    .is_some_and(|popup| event.surface == popup.surface);
            if on_popup {
                self.popup_menu_pointer(conn, &event.kind, x, y);
                continue;
            }
            if matches!(event.kind, PointerEventKind::Press { button, .. } if button == BTN_RIGHT) {
                let position = if on_main {
                    Some(panes::Point { x, y })
                } else if let Some(equalizer) = self
                    .equalizer
                    .as_ref()
                    .filter(|equalizer| event.surface == equalizer.surface)
                {
                    Some(panes::Point {
                        x: equalizer.position.x + x,
                        y: equalizer.position.y + y,
                    })
                } else {
                    let on_playlist = self
                        .playlist
                        .as_ref()
                        .filter(|playlist| event.surface == playlist.surface)
                        .map(|playlist| {
                            (playlist.position, playlist.width, playlist.height)
                        });
                    if let Some((position, pw, ph)) = on_playlist {
                        // Right-click on a track row selects it (keeping a multi-selection that
                        // already contains it) and pops the per-track menu instead.
                        let over_list = !self.playlist_state.shade
                            && x < pw - xubamp_skin::sprites::PLEDIT_RIGHT_TILE.w;
                        if let Some(row) =
                            over_list.then(|| self.playlist_state.row_at(x, y, ph)).flatten()
                        {
                            self.playlist_state.click_select(row);
                            self.redraw_playlist();
                            self.close_popup_menu();
                            self.open_playlist_track_menu_at(panes::Point {
                                x: position.x + x,
                                y: position.y + y,
                            });
                            continue;
                        }
                        Some(panes::Point {
                            x: position.x + x,
                            y: position.y + y,
                        })
                    } else {
                        None
                    }
                };
                if let Some(position) = position {
                    self.close_popup_menu();
                    self.open_main_menu_at(position);
                    continue;
                }
            }
            if self.popup_menu.is_some()
                && matches!(
                    &event.kind,
                    PointerEventKind::Press { button, .. } if *button == BTN_LEFT
                )
            {
                self.close_popup_menu();
            }
            let on_equalizer = !on_main
                && self
                    .equalizer
                    .as_ref()
                    .is_some_and(|equalizer| event.surface == equalizer.surface);
            let on_playlist = !on_main
                && self
                    .playlist
                    .as_ref()
                    .is_some_and(|pl| event.surface == pl.surface);
            // The three docked panes share one coordinate space (the main surface is the parent,
            // at 0,0), so a grab that began on one of them can be routed to it from any of them.
            let pane = if on_main {
                Some(Pane::Main)
            } else if on_equalizer {
                Some(Pane::Equalizer)
            } else if on_playlist {
                Some(Pane::Playlist)
            } else {
                None
            };
            if let Some(pane) = pane {
                // A click is what focuses a pane, in the absence of per-pane keyboard focus.
                if matches!(&event.kind, PointerEventKind::Press { .. }) {
                    self.active_pane = pane;
                }
                let (pane, x, y) = self.route_pane_event(pane, &event.kind, x, y);
                match pane {
                    // Skin space: double-size halves the raw coordinates back to 275x116.
                    Pane::Main => self.main_pointer(conn, &event.kind, x / self.scale(), y / self.scale()),
                    Pane::Equalizer => self.equalizer_pointer(conn, &event.kind, x, y),
                    Pane::Playlist => self.playlist_pointer(conn, &event.kind, x, y),
                }
                continue;
            }
            // A left release that landed anywhere else (one of the dialog windows, or a surface we
            // do not own) will never reach the pane holding the grab, so end the drag here instead
            // of leaving the pane stuck to the pointer.
            if self.pane_grab.is_some()
                && matches!(
                    &event.kind,
                    PointerEventKind::Release { button, .. } if *button == BTN_LEFT
                )
            {
                self.cancel_pane_grabs();
            }
            let on_jump = !on_main
                && self
                    .jump_win
                    .as_ref()
                    .is_some_and(|j| event.surface == *j.window.wl_surface());
            if on_jump {
                self.jump_pointer(conn, &event.kind, x, y);
                continue;
            }
            let on_preferences = !on_main
                && self
                    .preferences_win
                    .as_ref()
                    .is_some_and(|preferences| {
                        event.surface == *preferences.window.wl_surface()
                    });
            if on_preferences {
                self.preferences_pointer(conn, &event.kind, x, y);
                continue;
            }
            let on_file_info = !on_main
                && self
                    .file_info_win
                    .as_ref()
                    .is_some_and(|info| event.surface == *info.window.wl_surface());
            if on_file_info {
                self.file_info_pointer(conn, &event.kind, x, y);
                continue;
            }
            // Anything left belongs to some other surface (e.g. the cursor surface).
        }
    }
}

impl App {
    /// Where a docked pane's surface sits in the parent surface's coordinate space. The main
    /// window is the parent, so it is the origin.
    fn pane_origin(&self, pane: Pane) -> panes::Point {
        match pane {
            Pane::Main => panes::Point { x: 0, y: 0 },
            Pane::Equalizer => self.equalizer_position,
            Pane::Playlist => self
                .playlist
                .as_ref()
                .map_or(self.pl_position, |pl| pl.position),
        }
    }

    /// Decide which pane a pointer event belongs to, and translate its coordinates into that
    /// pane's surface-local space.
    ///
    /// A left press takes the grab; every event up to the matching release goes to the pane that
    /// took it. Wayland's implicit grab is meant to do this for us, but the panes are subsurfaces
    /// and a pane drag moves the surface out from under the pointer. Some compositors (KWin, and
    /// so every Plasma session) re-evaluate pointer focus anyway and hand the rest of the drag,
    /// including the button release, to whichever surface is now underneath. The pane never sees
    /// its release, keeps its drag or resize state, and then follows the bare pointer around on
    /// the next hover: the "playlist sticks to the cursor" and "cannot resize it" reports. Routing
    /// by the pressed pane makes a drag end where it started on any compositor.
    fn route_pane_event(
        &mut self,
        pane: Pane,
        kind: &PointerEventKind,
        x: i32,
        y: i32,
    ) -> (Pane, i32, i32) {
        let routing = route_grab(self.pane_grab, pane, kind);
        if routing.stale {
            self.cancel_pane_grabs();
        }
        self.pane_grab = routing.grab;
        let (x, y) = translate_pane_point(
            self.pane_origin(pane),
            self.pane_origin(routing.target),
            x,
            y,
        );
        (routing.target, x, y)
    }

    /// Drop every in-progress pane drag, resize, and press. The safety net for a button release
    /// that never reached us at all (delivered to a surface we do not own, or swallowed by a
    /// compositor-side grab): without it a pane would stay glued to the pointer.
    fn cancel_pane_grabs(&mut self) {
        self.pane_grab = None;
        self.armed_move = None;
        self.main_shade_on_release = false;
        if let Some(equalizer) = &mut self.equalizer {
            equalizer.drag = None;
        }
        if let Some(pl) = &mut self.playlist {
            pl.drag = None;
            pl.resize = None;
            pl.scrollbar_drag = false;
            pl.row_drag = None;
            pl.shade_on_release = false;
        }
    }

    /// Pointer handling for the main window: transport and slider hit-testing, the deferred
    /// title-bar drag, the windowshade double-click, and the wheel. `x`/`y` are skin-space.
    fn main_pointer(&mut self, conn: &Connection, kind: &PointerEventKind, x: i32, y: i32) {
        match *kind {
            PointerEventKind::Enter { .. } => {
                // Set a normal arrow cursor; without this the window shows whatever cursor was
                // active on entry (often an I-beam), which makes the title bar feel un-draggable.
                if let Some(pointer) = &self.pointer {
                    let _ = pointer.set_cursor(conn, CursorIcon::Default);
                }
            }
            PointerEventKind::Press { button, serial, .. } if button == BTN_LEFT => {
                let outcome = hit::on_press(&mut self.state, x, y);
                // A press on the title bar or the window body arms a window drag, but does NOT
                // start it yet: the compositor move is deferred until the pointer moves past a
                // threshold, so a click (or a near-miss on a small title-bar button) does not
                // jump the window. A second quick title-bar click is the classic windowshade
                // double-click, but its toggle is deferred to the release: if the pointer drags
                // past the threshold first, the user wanted a move, not a shade flip.
                if outcome.start_move {
                    self.armed_move = Some((x, y, serial));
                    if outcome.title_band {
                        let now = Instant::now();
                        let double = self
                            .title_last_click
                            .is_some_and(|at| now.duration_since(at) < DOUBLE_CLICK);
                        if double {
                            self.title_last_click = None;
                            self.main_shade_on_release = true;
                        } else {
                            self.title_last_click = Some(now);
                        }
                    } else {
                        // A body press is not part of a title double-click sequence.
                        self.title_last_click = None;
                    }
                }
                self.apply(outcome);
            }
            PointerEventKind::Motion { .. } => {
                // A moved-far-enough armed press becomes a compositor window drag: hand it off
                // with the original press serial, then let the compositor move the window until
                // release. Wayland has no client-set absolute position, so this is the classic
                // title-bar drag (extended to the whole dead surface of the window).
                if let Some((px, py, serial)) = self.armed_move {
                    if hit::exceeds_move_threshold(x - px, y - py) {
                        if let Some(seat) = &self.seat {
                            self.window.move_(seat, serial);
                        }
                        self.armed_move = None;
                        // A drag is not a double-click: neither the first half of the next one,
                        // nor a pending shade toggle waiting for release.
                        self.title_last_click = None;
                        self.main_shade_on_release = false;
                    }
                }
                // Drives slider dragging; inert otherwise. Wayland keeps delivering motion
                // during the implicit button grab, so a drag continues past the window edge.
                let outcome = hit::on_motion(&mut self.state, x, y);
                self.apply(outcome);
            }
            PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                // A release without crossing the threshold was a click, not a drag. If it
                // completed a title-bar double-click, toggle windowshade now.
                self.armed_move = None;
                let outcome = hit::on_release(&mut self.state, x, y);
                self.apply(outcome);
                if self.main_shade_on_release {
                    self.main_shade_on_release = false;
                    self.toggle_shade();
                }
            }
            PointerEventKind::Axis { vertical, .. } => {
                // Wheel over the main window: balance/seek over their controls, volume
                // anywhere else (the classic behaviour). Wheel-up is a negative axis value.
                let notches = if vertical.discrete != 0 {
                    -vertical.discrete
                } else {
                    -(vertical.absolute / 15.0).round() as i32
                };
                let outcome = hit::on_wheel(&mut self.state, x, y, notches);
                self.apply(outcome);
            }
            PointerEventKind::Leave { .. } => {
                self.armed_move = None;
                self.main_shade_on_release = false;
                // Cancel any in-progress button press so a button never stays stuck down.
                let needs_redraw = hit::on_leave(&mut self.state);
                if needs_redraw {
                    self.redraw();
                }
            }
            _ => {}
        }
    }
}

#[cfg(feature = "keyboard")]
impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        // Focus on EITHER of our windows enables shortcuts (Winamp's hotkeys are global), and lets
        // the jump-to-file query keep receiving keys after the playlist window is what's focused.
        if self.is_our_surface(surface) {
            self.keyboard_focus = true;
            self.preferences_keyboard_focus = self
                .preferences_win
                .as_ref()
                .is_some_and(|preferences| surface == preferences.window.wl_surface());
            self.file_info_keyboard_focus = self
                .file_info_win
                .as_ref()
                .is_some_and(|info| surface == info.window.wl_surface());
        }
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        if self.is_our_surface(surface) {
            self.keyboard_focus = false;
            self.preferences_keyboard_focus = false;
            self.file_info_keyboard_focus = false;
        }
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.on_key(&event, false);
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: Modifiers,
        _layout: u32,
    ) {
        self.modifiers = modifiers;
        // Mirror into the always-present bools the pointer handler reads for ctrl/shift-click.
        self.mod_ctrl = modifiers.ctrl;
        self.mod_shift = modifiers.shift;
    }
}

#[cfg(feature = "keyboard")]
impl App {
    /// Handle a key: gate on focus and modifiers, decode it to a [`hit::KeyPress`], and run it
    /// through the same [`hit::Outcome`] path as a pointer event. `is_repeat` is true for SCTK's
    /// synthesized auto-repeats, so [`hit::on_key`] ramps seek/volume while firing transport keys
    /// once.
    fn on_key(&mut self, event: &KeyEvent, is_repeat: bool) {
        // Events only reach a focused surface, but gate on our own flag so a trailing repeat right
        // after a focus loss can never fire.
        if !self.keyboard_focus {
            return;
        }
        if self.preferences_keyboard_focus && self.preferences_win.is_some() {
            self.preferences_key(event);
            return;
        }
        // The file-info box captures every key while it holds the focus (it edits text).
        if self.file_info_keyboard_focus && self.file_info_win.is_some() {
            self.file_info_key(event);
            return;
        }
        if self.popup_menu.is_some() {
            self.popup_menu_key(event);
            return;
        }
        // The jump-to-file dialog captures every key (text, Backspace, arrows, Enter, Escape) while
        // it is open.
        if self.jump_win.is_some() {
            self.jump_key(event);
            return;
        }
        // Plain shortcuts only (Shift/Caps merely change letter case). A Ctrl/Alt/Super chord is
        // otherwise left for the compositor, so e.g. Ctrl+X never triggers Play. Ctrl+T is the
        // classic clock-mode toggle and fires once rather than repeating while held.
        let m = self.modifiers;
        if m.ctrl && !m.alt && !m.logo && !is_repeat {
            match event.keysym {
                Keysym::t | Keysym::T => {
                    self.toggle_time_display();
                    return;
                }
                Keysym::p | Keysym::P => {
                    self.open_preferences();
                    return;
                }
                Keysym::d | Keysym::D => {
                    // Ctrl+D is the classic double-size toggle.
                    self.set_double_size(!self.double_size);
                    return;
                }
                Keysym::a | Keysym::A => {
                    // Ctrl+A selects every playlist row (only meaningful while the pane is open).
                    if self.playlist.is_some() && self.playlist_state.select_all() {
                        self.redraw_playlist();
                    }
                    return;
                }
                _ => {}
            }
        }
        // Alt+3 is the classic file-info box: the selected playlist row, else the current track.
        if m.alt && !m.ctrl && !m.logo && !is_repeat && event.keysym == Keysym::_3 {
            let selected = self
                .playlist
                .as_ref()
                .and_then(|_| self.playlist_state.selected.iter().min().copied());
            let query = match selected {
                Some(row) => FileInfoQuery::Row(row),
                None => FileInfoQuery::Current,
            };
            self.open_file_info(query);
            return;
        }
        if m.ctrl || m.alt || m.logo {
            return;
        }
        // With the playlist the focused pane, Up and Down walk its rows instead of nudging the
        // volume, the way the classic editor behaves once you click into it. The shaded strip has
        // no rows to walk, so it leaves them to the volume.
        if self.active_pane == Pane::Playlist && !self.playlist_state.shade {
            let step = match event.keysym {
                Keysym::Up => -1,
                Keysym::Down => 1,
                _ => 0,
            };
            if step != 0 {
                if let Some(height) = self.playlist.as_ref().map(|pl| pl.height) {
                    if self.playlist_state.move_cursor(step, height) {
                        self.redraw_playlist();
                    }
                    return;
                }
            }
        }
        // Del removes the selected playlist rows when the pane is open.
        if event.keysym == Keysym::Delete && self.playlist.is_some() {
            let rows = self.selected_rows();
            if !rows.is_empty() {
                self.request_playlist(PlaylistRequest::RemoveSelected(rows));
            }
            return;
        }
        let Some(key) = decode_key(event) else {
            return;
        };
        // J opens (toggles) the jump-to-file dialog rather than being a main-window shortcut.
        if key == hit::KeyPress::Char('j') {
            self.toggle_jump();
            return;
        }
        let outcome = hit::on_key(&mut self.state, key, is_repeat);
        self.apply(outcome);
    }

    fn file_info_key(&mut self, event: &KeyEvent) {
        let key = match event.keysym {
            Keysym::Escape => fileinfo::Key::Escape,
            Keysym::Return | Keysym::KP_Enter => fileinfo::Key::Enter,
            Keysym::Tab if self.modifiers.shift => fileinfo::Key::ShiftTab,
            Keysym::Tab => fileinfo::Key::Tab,
            Keysym::ISO_Left_Tab => fileinfo::Key::ShiftTab,
            Keysym::BackSpace => fileinfo::Key::Backspace,
            Keysym::Delete => fileinfo::Key::Delete,
            Keysym::Left => fileinfo::Key::Left,
            Keysym::Right => fileinfo::Key::Right,
            Keysym::Home => fileinfo::Key::Home,
            Keysym::End => fileinfo::Key::End,
            _ => {
                let Some(character) = event.utf8.as_deref().and_then(|text| text.chars().next())
                else {
                    return;
                };
                if character.is_control() {
                    return;
                }
                fileinfo::Key::Char(character)
            }
        };
        let outcome = self.file_info_state.key(key);
        self.apply_file_info(outcome);
    }

    fn popup_menu_key(&mut self, event: &KeyEvent) {
        let key = match event.keysym {
            Keysym::Escape => menu::MenuKey::Escape,
            Keysym::Return | Keysym::KP_Enter => menu::MenuKey::Enter,
            Keysym::Up => menu::MenuKey::Up,
            Keysym::Down => menu::MenuKey::Down,
            Keysym::Left => menu::MenuKey::Left,
            Keysym::Right => menu::MenuKey::Right,
            Keysym::Home => menu::MenuKey::Home,
            Keysym::End => menu::MenuKey::End,
            _ => {
                let Some(character) = event.utf8.as_deref().and_then(|text| text.chars().next())
                else {
                    return;
                };
                if character.is_control() {
                    return;
                }
                menu::MenuKey::Character(character)
            }
        };
        let Some(popup) = &mut self.popup_menu else {
            return;
        };
        let outcome = popup.interaction.key(&popup.model, key);
        self.apply_popup_outcome(outcome);
    }

    fn preferences_key(&mut self, event: &KeyEvent) {
        let key = match event.keysym {
            Keysym::Escape => preferences::Key::Escape,
            Keysym::Tab if self.modifiers.shift => preferences::Key::BackTab,
            Keysym::Tab => preferences::Key::Tab,
            Keysym::Up => preferences::Key::Up,
            Keysym::Down => preferences::Key::Down,
            Keysym::Left => preferences::Key::Left,
            Keysym::Right => preferences::Key::Right,
            Keysym::Home => preferences::Key::Home,
            Keysym::End => preferences::Key::End,
            Keysym::space => preferences::Key::Space,
            Keysym::Return | Keysym::KP_Enter => preferences::Key::Enter,
            _ => return,
        };
        let Some((width, height)) = self
            .preferences_win
            .as_ref()
            .map(|window| (window.width, window.height))
        else {
            return;
        };
        let outcome = self.preferences_state.key(key, width, height);
        self.apply_preferences(outcome);
    }

    /// Handle a key while the jump dialog is open: printable characters and Backspace edit the
    /// query, Up/Down move the highlighted match, Enter plays it and closes, Escape closes.
    fn jump_key(&mut self, event: &KeyEvent) {
        let h = self.jump_win.as_ref().map_or(jump::JUMP_H, |j| j.height);
        match event.keysym {
            Keysym::Escape => self.close_jump(),
            Keysym::Return | Keysym::KP_Enter => self.jump_confirm(),
            Keysym::Up => {
                self.jump_state.move_selection(-1, h);
                self.redraw_jump();
            }
            Keysym::Down => {
                self.jump_state.move_selection(1, h);
                self.redraw_jump();
            }
            Keysym::BackSpace => {
                let mut q = self.jump_state.query.clone();
                q.pop();
                self.jump_state.set_query(q, h);
                self.redraw_jump();
            }
            _ => {
                if let Some(c) = event.utf8.as_deref().and_then(|s| s.chars().next()) {
                    if !c.is_control() {
                        let mut q = self.jump_state.query.clone();
                        q.push(c);
                        self.jump_state.set_query(q, h);
                        self.redraw_jump();
                    }
                }
            }
        }
    }
}

/// Decode an SCTK key event into a main-window [`hit::KeyPress`], or `None` for unbound keys. The
/// arrow keys are matched on their layout-independent keysym; any other key is taken from its
/// produced text (`utf8`) folded to lowercase, so a letter shortcut follows the key's printed label
/// on the user's layout rather than a fixed physical position.
#[cfg(feature = "keyboard")]
fn decode_key(event: &KeyEvent) -> Option<hit::KeyPress> {
    use hit::KeyPress;
    match event.keysym {
        Keysym::Up => return Some(KeyPress::Up),
        Keysym::Down => return Some(KeyPress::Down),
        Keysym::Left => return Some(KeyPress::Left),
        Keysym::Right => return Some(KeyPress::Right),
        _ => {}
    }
    let ch = event.utf8.as_deref()?.chars().next()?;
    Some(KeyPress::Char(ch.to_ascii_lowercase()))
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_data_device!(App);
delegate_output!(App);
delegate_seat!(App);
delegate_pointer!(App);
#[cfg(feature = "keyboard")]
delegate_keyboard!(App);
delegate_shm!(App);
delegate_subcompositor!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_keeps_local_files_in_drag_order_and_decodes_escapes() {
        // What Nautilus writes: CRLF-separated, percent-encoded, sometimes with a comment line.
        let payload = "# a comment\r\n\
             file:///home/hec/Music/one.mp3\r\n\
             file://localhost/home/hec/Music/two%20-%20b.flac\r\n\
             \r\n\
             file:///home/hec/Music/caf%C3%A9.ogg\r\n";
        assert_eq!(
            parse_uri_list(payload),
            vec![
                PathBuf::from("/home/hec/Music/one.mp3"),
                PathBuf::from("/home/hec/Music/two - b.flac"),
                PathBuf::from("/home/hec/Music/café.ogg"),
            ]
        );
    }

    #[test]
    fn uri_list_drops_remote_and_malformed_entries() {
        let payload = "https://example.com/song.mp3\n\
             file://otherhost/home/hec/song.mp3\n\
             file:///home/hec/tru%.mp3\n\
             file:///home/hec/short%2\n\
             /home/hec/not-a-uri.mp3\n\
             file:///home/hec/good.mp3\n";
        assert_eq!(
            parse_uri_list(payload),
            vec![PathBuf::from("/home/hec/good.mp3")],
            "only the well-formed local file survives"
        );
    }

    #[test]
    fn a_drop_takes_the_files_and_leaves_the_folders() {
        let dir = std::env::temp_dir().join(format!("xubamp-drop-{}", std::process::id()));
        let subdir = dir.join("album");
        std::fs::create_dir_all(&subdir).expect("temp dir");
        let song = dir.join("song one.mp3");
        std::fs::write(&song, b"").expect("temp file");

        let payload = format!(
            "file://{}\r\nfile://{}\r\nfile://{}\r\n",
            song.display().to_string().replace(' ', "%20"),
            subdir.display(),
            dir.join("missing.mp3").display(),
        );
        let files = dropped_files(&payload);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            files,
            vec![song],
            "the folder and the dead path are skipped, the file is kept"
        );
    }

    #[test]
    fn pending_external_work_caps_the_idle_poll_delay() {
        assert_eq!(
            external_tick_delay(Duration::from_secs(1), true),
            MARQUEE_TICK
        );
        assert_eq!(external_tick_delay(VIS_SETTLE_TICK, true), VIS_SETTLE_TICK);
        assert_eq!(
            external_tick_delay(Duration::from_secs(1), false),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn playlist_shade_preserves_expanded_height_and_accepts_only_width() {
        let expanded = (350, 203);
        let (shown, remembered) = playlist_configured_size(true, expanded, (Some(425), Some(999)));
        assert_eq!(
            shown,
            (425, xubamp_skin::sprites::PLEDIT_SHADE_H),
            "mapped buffer is completely collapsed"
        );
        assert_eq!(
            remembered,
            (425, 203),
            "shade resize updates width without destroying expanded height"
        );

        let (restored, remembered) = playlist_configured_size(false, remembered, (None, None));
        assert_eq!(restored, (425, 203));
        assert_eq!(remembered, restored);
    }

    #[test]
    fn playlist_configure_clamps_each_expanded_dimension_to_the_classic_minimum() {
        let (shown, remembered) = playlist_configured_size(false, (400, 200), (Some(10), Some(20)));
        assert_eq!(
            shown,
            (
                xubamp_skin::sprites::PLEDIT_W,
                xubamp_skin::sprites::PLEDIT_H
            )
        );
        assert_eq!(remembered, shown);

        let (shade, remembered) = playlist_configured_size(true, shown, (Some(10), None));
        assert_eq!(
            shade,
            (
                xubamp_skin::sprites::PLEDIT_W,
                xubamp_skin::sprites::PLEDIT_SHADE_H
            )
        );
        assert_eq!(remembered.1, xubamp_skin::sprites::PLEDIT_H);
    }

    #[test]
    fn playlist_resize_snaps_to_the_classic_segment_grid() {
        let base = (
            xubamp_skin::sprites::PLEDIT_W,
            xubamp_skin::sprites::PLEDIT_H,
        );
        // Mid-segment requests round to the nearest whole 25x29 step from the 275x116 base.
        let (shown, _) = playlist_configured_size(false, base, (Some(280), Some(120)));
        assert_eq!(shown, base, "less than half a segment stays at the base");
        let (shown, _) = playlist_configured_size(false, base, (Some(290), Some(131)));
        assert_eq!(shown, (300, 145), "past halfway rounds up one segment");
        let (shown, _) = playlist_configured_size(false, base, (Some(451), Some(236)));
        assert_eq!(shown, (450, 232), "arbitrary sizes land on the grid");

        // The shade strip's width-only resize snaps to the same 25px columns.
        let (shown, remembered) = playlist_configured_size(true, base, (Some(340), None));
        assert_eq!(shown.0, 350);
        assert_eq!(remembered.0, 350);

        // A stored size (no drag in progress) passes through unsnapped, so a restored
        // session never jumps.
        let (shown, remembered) = playlist_configured_size(false, (451, 236), (None, None));
        assert_eq!(shown, (451, 236));
        assert_eq!(remembered, shown);
    }

    /// `n` numbered rows, like the player publishes them.
    fn rows(n: usize) -> Vec<pledit::Row> {
        (0..n)
            .map(|i| pledit::Row {
                title: format!("{}. track {i}", i + 1),
                ..Default::default()
            })
            .collect()
    }

    /// The classic playlist height shows 8 rows; scrolled to the end of a 60-row list, the view
    /// starts well past the playing track near the top.
    const H: i32 = xubamp_skin::sprites::PLEDIT_H;

    #[test]
    fn a_failed_connection_names_the_session_problem() {
        let raw = "Could not find wayland compositor";

        // An X11 login session: the common case, and the one the bare error explains least.
        let x11 = session_hint(raw, false, true);
        assert!(x11.starts_with(raw), "the underlying error is kept");
        assert!(x11.contains("X11 session"), "names what it found: {x11}");
        assert!(
            x11.contains("weston --backend=x11"),
            "offers a way to run it anyway: {x11}"
        );

        // A TTY or an SSH login: neither display variable is set.
        let bare = session_hint(raw, false, false);
        assert!(bare.contains("WAYLAND_DISPLAY is not set"), "{bare}");
        assert!(!bare.contains("X11 session"), "nothing to blame X11 for");

        // A Wayland session whose socket is unusable: not a session-type problem at all.
        let broken = session_hint(raw, true, false);
        assert!(broken.contains("WAYLAND_DISPLAY is set"), "{broken}");
        assert!(!broken.contains("login screen"), "{broken}");
    }

    #[test]
    fn a_new_track_scrolls_the_playlist_to_it() {
        let mut state = pledit::PlState::default();
        let mut followed = None;
        apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(60),
                current: Some(2),
                current_id: Some(1002),
            },
            H,
        );
        // Scrolled away to the bottom of the list by hand.
        state.scroll = 100.0;
        assert!(state.scroll_offset(H) > 40);

        // Playback advances to track 3: a different id, so the view follows it.
        let changed = apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(60),
                current: Some(3),
                current_id: Some(1003),
            },
            H,
        );
        assert!(changed, "a track change repaints");
        assert_eq!(state.scroll_offset(H), 3, "the playing row is back in view");
        assert_eq!(followed, Some(1003));
    }

    #[test]
    fn deleting_a_row_above_the_playing_track_leaves_the_scroll_alone() {
        let mut state = pledit::PlState::default();
        let mut followed = None;
        apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(60),
                current: Some(2),
                current_id: Some(1002),
            },
            H,
        );
        state.scroll = 100.0;
        let before = state.scroll_offset(H);
        assert!(before > 40, "scrolled far from the playing track");

        // One row above the playing track is removed: same track (same id), one shorter list, and
        // its index slides from 2 to 1. The view must not jump back to it.
        let changed = apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(59),
                current: Some(1),
                current_id: Some(1002),
            },
            H,
        );
        assert!(changed, "the shorter list still repaints");
        assert_eq!(state.current, Some(1), "the current row followed its track");
        assert_eq!(
            state.scroll, 100.0,
            "the scroll position is the user's, not playback's"
        );
        assert!(
            state.scroll_offset(H) >= before - 1,
            "the view stayed at the end of the list, not at the playing track"
        );
    }

    #[test]
    fn an_unchanged_view_neither_repaints_nor_scrolls() {
        let mut state = pledit::PlState::default();
        let mut followed = None;
        let view = || pledit::PlaylistView {
            rows: rows(60),
            current: Some(2),
            current_id: Some(1002),
        };
        assert!(apply_playlist_view(&mut state, &mut followed, view(), H));
        state.scroll = 100.0;
        assert!(
            !apply_playlist_view(&mut state, &mut followed, view(), H),
            "polling the same view again is a no-op"
        );
        assert_eq!(state.scroll, 100.0);
    }

    fn press() -> PointerEventKind {
        PointerEventKind::Press {
            time: 0,
            button: BTN_LEFT,
            serial: 1,
        }
    }

    fn release() -> PointerEventKind {
        PointerEventKind::Release {
            time: 0,
            button: BTN_LEFT,
            serial: 2,
        }
    }

    fn motion() -> PointerEventKind {
        PointerEventKind::Motion { time: 0 }
    }

    #[test]
    fn a_pane_drag_keeps_its_events_when_the_compositor_reroutes_them() {
        // The user presses the playlist's title bar and drags. On KWin the pane slides out from
        // under the pointer and the rest of the drag is delivered on the main surface instead.
        let after_press = route_grab(None, Pane::Playlist, &press());
        assert_eq!(after_press.target, Pane::Playlist);
        assert_eq!(after_press.grab, Some(Pane::Playlist));
        assert!(!after_press.stale);

        let moved = route_grab(after_press.grab, Pane::Main, &motion());
        assert_eq!(
            moved.target,
            Pane::Playlist,
            "motion belongs to the pane that took the press"
        );
        assert_eq!(moved.grab, Some(Pane::Playlist));

        let released = route_grab(moved.grab, Pane::Main, &release());
        assert_eq!(
            released.target,
            Pane::Playlist,
            "the release must reach the pane that is dragging, or it never stops"
        );
        assert_eq!(released.grab, None, "the grab ends with the button");
    }

    #[test]
    fn a_press_while_a_grab_is_open_abandons_the_stale_drag() {
        // A release that never arrived at all leaves the grab set; the next press must clear it
        // rather than let the old drag ride along.
        let routed = route_grab(Some(Pane::Playlist), Pane::Main, &press());
        assert!(routed.stale);
        assert_eq!(routed.grab, Some(Pane::Main));
        assert_eq!(routed.target, Pane::Main);
    }

    #[test]
    fn hover_and_wheel_events_are_never_rerouted() {
        for kind in [
            PointerEventKind::Enter { serial: 3 },
            PointerEventKind::Leave { serial: 4 },
        ] {
            let routed = route_grab(Some(Pane::Playlist), Pane::Main, &kind);
            assert_eq!(routed.target, Pane::Main, "{kind:?} stays on its surface");
            assert_eq!(routed.grab, Some(Pane::Playlist), "and keeps the grab");
        }
        // With no grab open, ordinary motion goes to the surface it arrived on.
        let routed = route_grab(None, Pane::Equalizer, &motion());
        assert_eq!(routed.target, Pane::Equalizer);
        assert_eq!(routed.grab, None);
    }

    #[test]
    fn a_pane_drag_rejects_a_coordinate_space_jump() {
        assert!(pane_drag_step_ok(40, -12));
        assert!(pane_drag_step_ok(MAX_PANE_DRAG_STEP, 0));
        assert!(!pane_drag_step_ok(0, 2496));
        assert!(!pane_drag_step_ok(-7393, 13117));
    }

    #[test]
    fn rerouted_coordinates_land_in_the_target_panes_space() {
        // The playlist sits at (40, 130) below the main window, which is the parent at (0, 0).
        let main = panes::Point { x: 0, y: 0 };
        let playlist = panes::Point { x: 40, y: 130 };
        // A point 12 px right and 5 px down from the main window's origin is 28 px left and 125 px
        // above the playlist's.
        assert_eq!(translate_pane_point(main, playlist, 12, 5), (-28, -125));
        // And back again.
        assert_eq!(translate_pane_point(playlist, main, -28, -125), (12, 5));
        // Same pane, unchanged.
        assert_eq!(translate_pane_point(playlist, playlist, 7, 9), (7, 9));
    }

    #[test]
    fn stopping_playback_does_not_scroll() {
        let mut state = pledit::PlState::default();
        let mut followed = None;
        apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(60),
                current: Some(2),
                current_id: Some(1002),
            },
            H,
        );
        state.scroll = 100.0;
        let before = state.scroll_offset(H);
        apply_playlist_view(
            &mut state,
            &mut followed,
            pledit::PlaylistView {
                rows: rows(60),
                current: None,
                current_id: None,
            },
            H,
        );
        assert_eq!(state.current, None);
        assert_eq!(state.scroll_offset(H), before, "nothing to follow");
    }
}
