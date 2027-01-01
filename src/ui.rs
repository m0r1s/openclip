//! The OpenClip window: library, editor and settings.
//! It runs as its own process (`openclip.exe --ui`). When the window is closed,
//! the process is gone and costs no RAM. It talks to the background program
//! with `openclip.ini` and window messages.
//!
//! How it works: `draw` paints the whole window and writes down each place that can be
//! clicked (`hits`). The mouse and the keyboard use that list. There are no child
//! windows, except one text field while the user types.

use crate::dust::{Dust, Piece};
use crate::audio::PARTS;
use crate::cut::Sound;
use crate::app::{autostart_is_on, load_icon, set_autostart, wide, Mark, WINDOW_CLASS, UI_CLASS, WM_APP_EVENT, WM_APP_INFO, WM_APP_PAUSE, WM_APP_RELOAD, WM_APP_SAVE, WM_APP_STATUS};
use crate::gfx::*;
use crate::media::{self, Binned, Clip, Player};
use crate::motion::Motion;
use crate::settings::{self, Settings};
use crate::{games, icons, num, order, screens, tidy, update};
use crate::num::{F, Within};
use std::cell::Cell;
use std::hash::Hash;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use crate::queue::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, SystemTime};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmFlush, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleFlushClipboard, OleInitialize, OleSetClipboard};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, ShellExecuteW, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_PLAYER: u32 = WM_APP + 20;
const WM_WORKER: u32 = WM_APP + 21;
const EM_SETSEL: u32 = 0x00b1;
const EM_GETSEL: u32 = 0x00b0;

pub const LENGTHS: [(u32, &str); 6] = [(15, "15 s"), (30, "30 s"), (60, "1 min"), (120, "2 min"), (300, "5 min"), (600, "10 min")];
const RATES: [(u32, &str); 3] = [(30, "30"), (60, "60"), (120, "120")];
/// Orders of the library.
const SORTS: [(u32, &str); 5] = [(0, "Newest"), (1, "Oldest"), (2, "Longest"), (3, "Largest"), (4, "Name")];
const HEIGHTS: [(u32, &str); 4] = [(0, "Screen"), (1440, "1440p"), (1080, "1080p"), (720, "720p")];

/// Width of the buttons with the sound devices, and of their menus.
const DEVICE_W: f32 = 300.0;
/// The width of the menu with the separate sounds.
const PARTS_W: f32 = 356.0;

/// Pictures in the timeline.
const STRIP: usize = 12;
/// Smallest inner size of the window. The test `fits_all_sizes` checks it.
/// With this height a 16:9 clip fills the panel of the viewer: (1120 - 2 GAP) * 9 / 16 + TOP + GAP.
const MIN: (f32, f32) = (1120.0, 683.0);
/// Size of the window at the first start.
/// A 16:9 clip fills the panel here too.
const WIN: (f32, f32) = (1280.0, 773.0);
/// Height of the title bar.
const BAR: f32 = 44.0;
/// How bright the outline of the window is.
const LINE: f32 = 0.16;
/// Top of the main panel: the same space under the title bar as at the other sides.
const TOP: f32 = BAR + GAP;
/// The place under the mouse, for elements without an own surface: how much lighter it is.
const HOVER: f32 = 0.08;
/// Speed of a change of the view: it is complete after about 0.2 s.
const TURN: f32 = 34.0;
/// Space between the window edge and the main panel.
const GAP: f32 = 10.0;

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
enum Page {
    Library,
    Viewer,
    Editor,
    Settings,
    /// The technical values. Opens from the settings.
    Values,
}

/// Deleted clips that turn to dust. After that the dust waits for "Undo", as long as the message is there.
struct Ash {
    d: Dust,
    clips: Vec<PathBuf>,
    /// The window at the moment of the delete: size, view and place in the list.
    size: (f32, f32),
    page: Page,
    scroll: f32,
    /// The clips come back: the time runs backwards.
    back: bool,
}

/// A cut was saved: the parts that are gone fall to dust, and the rest grows to the full timeline.
struct Snip {
    /// The parts that stay.
    rest: Vec<Rest>,
    h: usize,
    t: f32,
}

/// One of them as a picture, with its start and end in the old timeline and in the new one.
struct Rest {
    px: Vec<u8>,
    w: usize,
    from: (f32, f32),
    to: (f32, f32),
}

impl Snip {
    /// The rest waits for the dust, then it grows, then the new timeline fades in.
    const WAIT: f32 = 0.50;
    const GROW: f32 = 0.42;
    const FADE: f32 = 0.18;

    /// Start and end of a part now.
    fn place(&self, r: &Rest) -> (f32, f32) {
        let k = ((self.t - Snip::WAIT) / Snip::GROW).within(0.0, 1.0);
        let k = k * k * (3.0 - 2.0 * k);
        (r.from.0 + (r.to.0 - r.from.0) * k, r.from.1 + (r.to.1 - r.from.1) * k)
    }

    /// Start and end of all parts together.
    fn ends(&self) -> (f32, f32) {
        (self.rest.first().map_or(0.0, |r| self.place(r).0), self.rest.last().map_or(1.0, |r| self.place(r).1))
    }

    fn alpha(&self) -> f32 {
        1.0 - ((self.t - Snip::WAIT - Snip::GROW) / Snip::FADE).within(0.0, 1.0)
    }
}

/// A part of the clip that stays, in seconds. The `id` stays the same while the user pulls its ends.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Part {
    id: u32,
    a: f64,
    b: f64,
}

struct Undo {
    files: Vec<Binned>,
    favs: Vec<PathBuf>,
    /// What the user looked at, and the place in the clip.
    view: View,
    pos: f64,
    /// The view after the delete.
    then: View,
}

#[derive(Clone, PartialEq, Debug)]
struct View {
    page: Page,
    clip: Option<PathBuf>,
}

/// The open text field. A hidden field of Windows takes the keys, so copy, undo and all languages work.
/// The window draws the text, so it moves with the rest.
#[derive(Default)]
struct Ink {
    text: Vec<u16>,
    /// The selection, and the end of it that moves.
    sel: (u32, u32),
    caret: u32,
    /// Letters that are out of view at the left side, in pixels.
    scroll: f32,
    /// The caret blinks. This is its state.
    off: bool,
    /// The mouse selects text: the letter where it started.
    from: Option<u32>,
    /// The place of the field, the left end of its text, size and weight of the letters.
    at: R,
    left: f32,
    font: (f32, bool),
    /// The length that the text means, for `Field::Length`.
    seconds: u32,
}

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
enum Field {
    Search,
    Rename,
    /// The own text in the clip names, in the settings.
    Text,
    /// The own length of a key.
    Length(usize),
    /// The name of an own game.
    Game(usize),
}

/// In `Act::Hotkey`: the key for recordings. The keys for clips have small numbers.
const RECORD_KEY: usize = 99;

/// Everything that a click can do.
#[derive(Clone, PartialEq, Debug, Hash)]
enum Act {
    Nothing,
    Min,
    Max,
    Close,
    Back,
    Forward,
    Go(Page),
    Save,
    Search,
    ClearSearch,
    Open(PathBuf),
    Menu(PathBuf),
    CloseMenu,
    Edit(PathBuf),
    Rename(PathBuf),
    Copy(PathBuf),
    /// Make the clip small and copy it.
    Discord(PathBuf),
    DiscordMb(u32),
    /// The storage limit in GB, 0 = off.
    Limit(u32),
    Show(PathBuf),
    Delete(PathBuf),
    Fav(PathBuf),
    FavOnly,
    SortMenu,
    Sort(u32),
    /// Show only this game. The key from `games::key`, empty = all.
    Game(String),
    Column,
    Preset(u32),
    /// A part of the clip names: 0 to 2 = `settings::TOKENS`, 3 = the own text.
    Part(u32),
    NameText,
    /// The slider for the own length of a key.
    Span(usize),
    Pick(PathBuf),
    PickAll,
    PickNone,
    DeletePicked,
    /// Bring the deleted clips back.
    Undo,
    /// The answer to "Delete?".
    Yes,
    No,
    Pause,
    /// Start a recording, or stop it.
    Record,
    /// No key for that.
    RecordKeyGone,
    /// To the hotkey setting, because another program uses the key.
    FixKey,
    /// The level line in the timeline.
    Gain,
    GainReset,
    /// The menu with the separate sounds.
    SoundMenu,
    /// One sound on or off: its number, or `PARTS` = the whole sound of a clip without parts.
    PartOff(usize),
    PartLevel(usize),
    Prev,
    Next,
    Mute,
    Volume,
    Full,
    Play,
    Seek,
    /// The start of the first part and the end of the last one.
    TrimA,
    TrimB,
    /// The start (false) or the end (true) of a part between them.
    End(usize, bool),
    /// The line under a timeline that is zoomed in.
    Pan,
    /// Split the clip at the playhead.
    Split,
    /// The part at the playhead goes away.
    PartGone,
    /// What is missing at the playhead comes back.
    PartBack,
    /// The last change of the timeline goes back.
    StepBack,
    SaveMenu,
    /// Save the changes of the editor. True = in place of the old clip.
    SaveCut(bool),
    /// The length of a key: which key, seconds.
    Length(usize, u32),
    Fps(u32),
    Height(u32),
    Bitrate,
    Desktop,
    Mic,
    MicVolume,
    /// The screen to record: its id.
    Screen(String),
    ScreenAuto,
    OnlyGame,
    WhileGame,
    /// The menu with the sound devices, true = microphones. Then the choice: the id, empty = the default one.
    DeviceMenu(bool),
    Device(bool, String),
    /// The menu with the video encoders. Then the choice: the name, empty = automatic.
    EncoderMenu,
    Encoder(String),
    /// The video format: a number in `codec::ALL`. And the page of the Store with its player.
    Format(u32),
    Extension,
    /// The replay: 0 = in RAM, 1 = on the disk.
    Disk(u32),
    Stretch(u32),
    Popup,
    Corner(u32),
    Date(u32),
    Folders,
    /// The status in Discord.
    Status,
    Sound,
    Autostart,
    /// Ask for a new version once per day.
    Updates,
    Log,
    LogFolder,
    /// Ask now.
    Look,
    /// Load the new version and start again.
    Update,
    Hotkey(usize),
    KeyAdd,
    KeyGone(usize),
    /// The menu with the programs that can be an own game. Then the choice: file and name.
    GameMenu,
    GameAdd(String, String),
    /// Choose the program of a game in a window of Windows.
    GameFile,
    GameName(usize),
    GameGone(usize),
    /// The sound tracks: 0 = automatic, 1 = the programs that the user chose.
    ByHand(u32),
    /// As the ones for games.
    ProgramMenu,
    ProgramAdd(String, String),
    ProgramFile,
    ProgramGone(usize),
    Folder,
    Browse,
}

#[derive(Clone, PartialEq)]
enum Menu {
    Clip(PathBuf),
    Sort,
    /// How to save in the editor.
    Save,
    /// The save button in the title bar.
    Pill,
    /// The loudness of each sound in the editor.
    Parts,
    /// The sound devices, true = microphones.
    Devices(bool),
    Encoders,
    /// The open programs, to add a missing game.
    Games,
    /// The same for a sound track.
    Programs,
}

/// One line of a menu.
enum Line {
    Head(&'static str),
    /// Text, icon, action, chosen, text on the right: the key, or a number.
    Item(String, &'static str, Act, bool, String),
    /// Icon, name and loudness of a sound.
    Part(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Face {
    Flat,
    White,
    Red,
}

/// What the save button shows.
#[derive(Clone, Copy, PartialEq, Hash)]
enum Pill {
    /// The recorder does not run.
    Start,
    Paused,
    /// It waits for a game.
    NoGame,
    /// It starts.
    Wait,
    /// It runs.
    Save,
    Saving,
    Saved,
    Failed,
    /// It cannot record now, for example without a screen.
    Broken,
    /// It runs, but another program has the hotkey.
    Key,
    DiskFull,
    NoFolder,
}

/// Can a clip be written to this folder? `need` is its size in bytes.
/// The recorder makes a missing folder again, so only a missing drive is an error.
fn disk(folder: &Path, need: u64) -> Option<Pill> {
    if !folder.ancestors().any(|p| p.is_dir()) {
        return Some(Pill::NoFolder);
    }
    media::free_space(folder).filter(|f| *f < need).map(|_| Pill::DiskFull)
}

/// The sign in the save button: four short lines, and their width. All signs have four, so each can become each other.
type Sign = ([[f32; 4]; 4], f32);

impl Pill {
    /// Turns of the balls, in radians per second. 0 = this sign has no balls.
    fn speed(self) -> f32 {
        match self {
            Pill::Wait => 3.2,
            Pill::Save => 1.7,
            Pill::Saving => 9.0,
            _ => 0.0,
        }
    }

    fn sign(self, turn: f32) -> Sign {
        let balls = |rad: f32, w: f32| {
            let mut v = [[0.0; 4]; 4];
            for (i, b) in v.iter_mut().enumerate() {
                let a = turn + i as f32 * std::f32::consts::FRAC_PI_2;
                let (x, y) = (rad * a.cos(), rad * a.sin());
                *b = [x, y, x, y];
            }
            (v, w)
        };
        match self {
            Pill::Start | Pill::Paused | Pill::NoGame => {
                let (a, b) = ([-3.1, -3.9, -3.1, 3.9], [3.1, -3.9, 3.1, 3.9]);
                ([a, a, b, b], 3.2)
            }
            Pill::Wait | Pill::Save => balls(5.0, 3.7),
            Pill::Saving => balls(3.5, 3.5),
            Pill::Saved => {
                let b = [-1.7, 3.7, 5.3, -3.5];
                ([[-5.1, 0.3, -1.7, 3.7], b, b, b], 2.1)
            }
            Pill::Failed | Pill::Broken => {
                let (a, b) = ([-4.0, -4.0, 4.0, 4.0], [4.0, -4.0, -4.0, 4.0]);
                ([a, a, b, b], 2.1)
            }
            Pill::Key | Pill::DiskFull | Pill::NoFolder => {
                let (a, b) = ([0.0, -5.2, 0.0, 1.0], [0.0, 5.0, 0.0, 5.0]);
                ([a, a, b, b], 2.4)
            }
        }
    }
}

/// Clips that need a thumbnail. The last one in the list is made first: it is on the screen now.
#[derive(Default)]
struct Queue {
    list: Mutex<VecDeque<PathBuf>>,
    bell: Condvar,
}

enum Job {
    /// Sound line and pictures for the timeline. The number tells if somebody still wants them.
    Strip(PathBuf, u64),
    /// Clip, start, end, loudness, and true to replace the clip.
    Cut(PathBuf, Vec<(f64, f64)>, Sound, bool),
    /// For Discord: clip, start, end, sound, limit in MB.
    Share(PathBuf, Vec<(f64, f64)>, Sound, u32),
}

enum Done {
    Thumb(PathBuf, Option<Img>, Option<f64>),
    Strip(PathBuf, usize, Img),
    Levels(PathBuf, Vec<f32>),
    /// The names of the separate sounds of the clip, and the length of one picture.
    Parts(PathBuf, (Vec<String>, f64)),
    /// How much of the file for Discord is done, then the file.
    Step(f32),
    /// True: the copy has no sound, because Windows cannot decode it.
    Shared(PathBuf, Option<(PathBuf, bool)>),
    /// The old clip, the new one, and true when it took the place of the old one.
    Cut(PathBuf, Option<PathBuf>, bool),
    /// The sound devices: desktop sound, microphones.
    Devices([Vec<(String, String)>; 2]),
    /// For each format: the names of the video encoders, and if Windows can play it.
    Encoders([(Vec<String>, bool); 3]),
    /// What is known about a new version.
    Update(update::State),
    /// The new version is in place, or it is not.
    Installed(bool),
}

struct Ui {
    hwnd: HWND,
    g: Gfx,
    surf: Option<Surface>,
    scale: f32,
    w: f32,
    h: f32,
    s: Settings,
    /// The settings as they are in the file. `s` goes back to them when a save fails.
    kept: Settings,
    /// 0 = the background program does not run, 2 = recording
    state: isize,
    autostart: bool,
    update: update::State,
    /// The new version is in place: start again when the window is closed.
    restart: bool,
    /// The user closed the window, but a cut or a copy is not complete. The window is hidden until then.
    closing: bool,
    /// For threads that work for the window.
    tell: Sender<Done>,

    view: View,
    back: Vec<View>,
    forward: Vec<View>,
    mouse: (f32, f32),
    hits: Vec<(R, Act)>,
    focus: Option<Act>,
    down: Option<(Act, R, f32, f32)>,
    menu: Option<(f32, f32, Menu)>,
    /// True while the menu itself is drawn: only its lines react to the mouse.
    in_menu: bool,
    /// Text, time, and true for an error.
    note: Option<(String, Instant, bool)>,

    // Motion
    mo: Motion,
    /// The timer for movements runs.
    ticking: Cell<bool>,
    /// Counts the changes of the view.
    turn: u32,
    /// Keep the last picture before the next one is drawn, for the soft change.
    keep: bool,
    /// The window went to or from full screen: where the picture was before, and when.
    grow: Option<(R, Instant)>,
    /// While the picture gets smaller, it lies over the whole window. Its place now.
    on_top: Option<(R, f32)>,
    /// Windows 11 draws the line around the window. Only it knows where the corners are round.
    framed: bool,
    calm: bool,
    /// The next clip plays at once, because the one before it played.
    go_on: bool,
    /// The elements lie on the clip.
    on_video: bool,
    /// When this view came.
    view_time: Instant,

    /// Selected clips in the library, and the last one that was clicked.
    picked: HashSet<PathBuf>,
    pick_from: Option<PathBuf>,
    /// "Delete these clips?"
    confirm: Option<Vec<PathBuf>>,
    confirm_was: Option<Vec<PathBuf>>,
    /// The question is about this new storage limit.
    limit_ask: Option<u32>,
    /// The question is about clips that do not fit in the recycle bin, since this moment.
    forever: Option<Instant>,

    /// The sign in the save button: what it shows, the sign before, the time of the change.
    pill_now: Pill,
    pill_old: Sign,
    pill_at: Instant,
    /// The angle of the balls, and when it was counted.
    spin: (f32, Instant),
    spin_on: bool,
    /// Where the sign is, and the colour around it.
    pill_box: (R, C),
    /// While the buffer fills: the part of the button from here on is grey. And the colour of the sign.
    pill_edge: (f32, C),
    pill_ink: C,
    /// Left side and width of the button.
    pill_at_x: (f32, f32),
    /// ms in the buffer, only until it is full.
    filled: Option<u32>,
    /// Keys that another program has: one bit for each key.
    keys_bad: u32,
    /// Another program has the key for a recording.
    record_bad: bool,
    /// How long the recording is, in ms, and when the recorder told it.
    film: Option<u32>,
    film_at: Instant,
    /// When the recorder gave this number.
    filled_at: Instant,
    /// What is wrong while the recorder runs: `Key`, `DiskFull` or `NoFolder`.
    trouble: Option<Pill>,
    size: (f32, f32),
    /// What is drawn now only fades out.
    ghost: bool,
    menu_was: Option<(f32, f32, Menu)>,
    note_was: Option<(String, Instant, bool)>,
    focus_at: R,
    view_at: R,
    lib_frame: u64,
    /// The clips of the last picture of the library, and when another one came into the list.
    listed: HashSet<PathBuf>,
    list_time: Instant,
    shown: Vec<(Clip, R)>,
    gone: Vec<(Clip, R)>,
    dust: Option<Ash>,
    snip: Option<Snip>,
    /// The last delete, for "Undo".
    undo: Option<Undo>,
    undo_was: bool,
    /// View and place in the list when the pictures for the dust were taken.
    dust_from: (Page, f32),
    /// The other clips keep their places until this moment, so that the dust is easy to see.
    hold: Option<HashMap<PathBuf, usize>>,
    /// Pictures in the column of the editor that are on the screen.
    pick_at: Vec<(PathBuf, R)>,
    img_at: HashMap<PathBuf, Instant>,
    jumped: Instant,

    /// Scroll place of the clip column in the editor.
    pick_to: f32,
    pick_len: f32,
    pick_find: bool,

    /// Counts the clips that were opened, also without a change of the view.
    open_nr: u32,
    /// The clip whose first picture is on the graphics card.
    loaded_nr: u32,
    /// 1 = the new view comes from the right, -1 = from the left, 0 = it only fades.
    side: f32,
    /// Where the picture was before: it glides from there to its new place.
    fly: Option<R>,
    /// The clip that goes back to its card in the library.
    land: Option<(PathBuf, R)>,
    video_at: R,
    /// The picture before the first one of the new clip.
    last_pic: Option<Img>,
    /// Place and length of the library list, while another view is open.
    lib_scroll: (f32, f32),
    filter_at: R,
    /// Key of the game that the library shows. Empty = all.
    game: String,
    last_edit: Option<PathBuf>,
    /// Time of a click on "Save clip", and the result with its time.
    asked_save: Option<Instant>,
    saved: Option<(bool, Instant)>,

    /// The key in the settings that waits for a button.
    capture_key: Option<usize>,
    /// A name for each line of the keys, so a line keeps its motion when another line goes.
    key_ids: Vec<u32>,
    /// The next "button up" of a mouse button belongs to the choice of a key.
    key_mouse: bool,
    screens: Vec<screens::Screen>,
    /// The sound devices. None = not known yet.
    devices: Option<[Vec<(String, String)>; 2]>,
    /// The places of the two buttons with the devices.
    device_at: [R; 2],
    encoders: Option<[(Vec<String>, bool); 3]>,
    encoder_at: R,
    /// The open programs when the menu for a missing game opened, and the place of its button.
    programs: Vec<(String, String)>,
    games_at: R,
    programs_at: R,
    /// The technical values from the recorder, their time, and what they were before.
    stats: HashMap<String, String>,
    stats_time: Instant,
    stats_at: (Instant, HashMap<String, String>),
    field: Option<(HWND, Field)>,
    ink: Ink,

    clips: Vec<Clip>,
    imgs: HashMap<PathBuf, Img>,
    asked: HashSet<PathBuf>,
    query: String,
    favs: HashSet<PathBuf>,
    /// The file with the favorites is there, but nobody could read it yet.
    favs_unread: bool,
    fav_only: bool,
    scroll: f32,
    scroll_to: f32,
    content: f32,

    player: Option<Player>,
    /// Pictures of the timeline: the one before, the new one and its time.
    strip: Vec<(Option<Img>, Option<Img>, Instant)>,
    wave: Vec<f32>,
    wave_was: Vec<f32>,
    wave_nr: u32,
    /// The parts that stay, in order. Two that touch are a split. Empty: the clip is not open yet.
    pieces: Vec<Part>,
    piece_nr: u32,
    /// `pieces` before each change, for Ctrl+Z.
    steps: Vec<Vec<Part>>,
    /// The part that went away or came back just now: from, to, away.
    fade: Option<(f64, f64, bool, Instant)>,
    /// The part of the timeline that is visible, from 0 to 1, and where it is just now on its way there.
    look: (f64, f64),
    seen: (f64, f64),
    /// While the user pulls an end: from the mouse to the end in pixels, and where the playhead was.
    grab: (f32, f64),
    pan_from: f64,
    /// Loudness of the new clip. 1.0 = no change.
    gain: f32,
    /// The separate sounds: the level, and false when it is off.
    parts: [(f32, bool); PARTS],
    /// Their names. Empty: the open clip has only one sound.
    has: Vec<String>,
    /// The length of one picture in seconds.
    one: f64,
    /// The loudness and the mouse at the start of a drag.
    gain_from: (f32, f32),
    /// The place of the timeline, for the level line.
    wave_box: R,
    /// A cut runs.
    saving: bool,
    save_at: R,
    /// What the button for a part says while it goes away.
    part_stays: bool,
    /// The clip that becomes small for Discord, and how much of it is done.
    sharing: Option<(PathBuf, f32)>,
    /// The last one that is ready, and when.
    shared: Option<(PathBuf, Instant)>,
    sound_at: R,
    drag_pos: Option<f64>,
    /// The window place before full screen.
    full: Option<(WINDOWPLACEMENT, RECT, i32)>,
    moved: Instant,
    /// Volume before mute.
    loud: u32,

    queue: Arc<Queue>,
    /// Thumbnails that this picture needs now, and those that the next ones will need.
    want: Vec<PathBuf>,
    ahead: Vec<PathBuf>,
    /// A worker for cuts, and one for the timeline.
    jobs: Sender<Job>,
    strips: Sender<Job>,
    wanted: Arc<AtomicU64>,
    done: Receiver<Done>,
}

/// The last answer of the recorder. It arrives while the window waits for it.
static ANSWER: Mutex<String> = Mutex::new(String::new());

static mut UI: *mut Ui = std::ptr::null_mut();

/// "0:30" or "1:02:05"
pub fn clock(s: f64) -> String {
    let t = s.round() as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

pub fn length_name(seconds: u32) -> String {
    match seconds {
        60 => "minute".into(),
        s if s >= 60 && s % 60 == 0 => format!("{} minutes", s / 60),
        s if s > 60 => format!("{}:{:02} minutes", s / 60, s % 60),
        s => format!("{s} seconds"),
    }
}

pub fn length_short(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m}:{s:02}"),
    }
}

/// For more than one: "1 clip", "2 clips".
fn clips_name(n: usize) -> String {
    format!("{n} clip{}", if n == 1 { "" } else { "s" })
}

/// The name of a video encoder for people: "NVIDIA H.264 Encoder MFT" is "NVIDIA H.264".
fn encoder_name(n: &str) -> String {
    n.replace(" Encoder", "").replace(" MFT", "")
}

fn size_name(b: u64) -> String {
    let mb = b as f64 / 1e6;
    if mb >= 1000.0 {
        format!("{:.1} GB", F(mb / 1000.0))
    } else {
        format!("{:.0} MB", F(mb.max(1.0)))
    }
}

fn local(t: SystemTime) -> SYSTEMTIME {
    let ns = t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ns as u32, dwHighDateTime: (ns >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let _ = FileTimeToSystemTime(&ft, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc);
    }
    loc
}

fn day_name(t: SystemTime) -> String {
    let d = local(t);
    let same = |o: SYSTEMTIME| (o.wYear, o.wMonth, o.wDay) == (d.wYear, d.wMonth, d.wDay);
    let now = SystemTime::now();
    if same(local(now)) {
        return "Today".into();
    }
    if same(local(now - std::time::Duration::from_secs(86400))) {
        return "Yesterday".into();
    }
    const M: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let month = M[(d.wMonth.clamp(1, 12) - 1) as usize];
    if d.wYear == local(now).wYear {
        format!("{} {month}", d.wDay)
    } else {
        format!("{} {month} {}", d.wDay, d.wYear)
    }
}

/// The title of a clip: the name that the user gave, else the game, else the time.
fn title(c: &Clip) -> String {
    let name = c.name();
    // "... cut" and "... cut 2" come from the editor.
    let (base, end) = match name.rfind(" cut") {
        Some(i) if name[i + 4..].trim().bytes().all(|b| b.is_ascii_digit()) => name.split_at(i),
        _ => (name.as_str(), ""),
    };
    match games::bare(base) {
        None => name,
        Some(b) if !b.is_empty() => b + end,
        Some(_) => c.game.clone().unwrap_or_else(|| clock_time(c.time)) + end,
    }
}

fn clock_time(t: SystemTime) -> String {
    let t = local(t);
    format!("{:02}:{:02}", t.wHour, t.wMinute)
}

/// "21:48", "Yesterday" or "17 Sep"
fn when(c: &Clip) -> String {
    let d = day_name(c.time);
    if d == "Today" {
        return if title(c) == clock_time(c.time) { d } else { clock_time(c.time) };
    }
    let mut w = d.split(' ');
    match (w.next(), w.next(), w.next()) {
        (Some(n), Some(m), None) => format!("{n} {}", &m[..3]),
        (Some(n), Some(m), Some(y)) => format!("{n} {} {y}", &m[..3]),
        _ => d,
    }
}

/// First letters and numbers: "cs2" for "Counter-Strike 2".
fn short_name(game: &str) -> String {
    game.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).map(|w| if w.bytes().all(|b| b.is_ascii_digit()) { w.to_string() } else { w[..w.chars().next().unwrap().len_utf8()].to_lowercase() }).collect()
}

/// Copies length and game from the last scan. Gives back the clips that are new, or that were not complete then:
/// these need a new thumbnail. With an index, because a search in a list of 1000 clips stops the window for 50 ms.
fn keep_known<'a>(new: &'a mut [Clip], old: &[Clip]) -> Vec<&'a mut Clip> {
    let old: HashMap<&Path, &Clip> = old.iter().map(|c| (c.path.as_path(), c)).collect();
    let mut other = vec![];
    for c in new {
        match old.get(c.path.as_path()) {
            Some(o) if o.bytes == c.bytes => (c.len, c.game) = (o.len, o.game.clone()),
            _ => other.push(c),
        }
    }
    other
}

pub fn open_window(args: &[String]) {
    crate::app::again(&args.iter().map(|a| a.as_ref()).collect::<Vec<_>>());
}

/// False when animations are off in Windows. Then nothing moves here too.
pub fn animations() -> bool {
    let mut on = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
    on.as_bool()
}

/// Wait for the next picture of the screen.
pub unsafe fn next_frame() {
    if DwmFlush().is_err() {
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
}

unsafe fn tray_window() -> Option<HWND> {
    #[cfg(test)]
    if let Some(h) = tests::FAKE.with(|f| f.get()) {
        return Some(HWND(h as *mut _));
    }
    FindWindowW(WINDOW_CLASS, w!("OpenClip")).ok().filter(|h| !h.is_invalid())
}

/// Thumbnails. Several of these run at the same time.
fn thumbs(queue: Arc<Queue>, done: Sender<Done>, hwnd: isize) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        loop {
            let p = {
                let mut l = queue.list.lock().unwrap();
                loop {
                    match l.pop_back() {
                        Some(p) => break p,
                        None => l = queue.bell.wait(l).unwrap(),
                    }
                }
            };
            let (i, l) = media::thumb(&p, 336);
            if done.send(Done::Thumb(p, i, l)).is_err() {
                return;
            }
            if hwnd != 0 {
                let _ = PostMessageW(HWND(hwnd as *mut _), WM_WORKER, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// The shortest part. An encoder needs some pictures.
const LEAST: f64 = 0.2;

/// The length of all parts together.
fn long(parts: &[(f64, f64)]) -> f64 {
    parts.iter().map(|p| p.1 - p.0).sum()
}

/// Timeline pictures and cuts are made here, so the window never waits.
fn worker(jobs: Receiver<Job>, done: Sender<Done>, hwnd: isize, wanted: Arc<AtomicU64>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let tell = |d: Done| {
            let ok = done.send(d).is_ok();
            if ok && hwnd != 0 {
                let _ = PostMessageW(HWND(hwnd as *mut _), WM_WORKER, WPARAM(0), LPARAM(0));
            }
            ok
        };
        for j in jobs {
            let d = match j {
                Job::Strip(p, nr) => {
                    // Another clip is open now: stop at once.
                    let go_on = || wanted.load(Ordering::Relaxed) == nr;
                    if go_on() {
                        tell(Done::Parts(p.clone(), crate::cut::parts(&p)));
                        if let Ok(v) = media::levels(&p, 240, &go_on) {
                            tell(Done::Levels(p.clone(), v));
                        }
                        let _ = media::each_frame(&p, STRIP, 160, &mut |i, img| go_on() && tell(Done::Strip(p.clone(), i, img)));
                    }
                    continue;
                }
                Job::Share(p, parts, how, mb) => {
                    let last = std::cell::Cell::new(0.0f32);
                    let new = crate::share::small(&p, &parts, &how, mb, &|x| {
                        if (x - last.get()).abs() > 0.02 {
                            last.set(x);
                            tell(Done::Step(x));
                        }
                    });
                    match &new {
                        Ok(_) => crate::log::note(format!("Copy for Discord made: {:.1} s, up to {mb} MB", F(long(&parts)))),
                        Err(e) => crate::log::fault(format!("No copy for Discord: {e}")),
                    }
                    Done::Shared(p, new.ok())
                }
                Job::Cut(p, parts, how, over) => {
                    let new = media::trim(&p, &parts, &how, over);
                    match &new {
                        Ok(_) => crate::log::note(format!("Cut saved: {:.1} s in {} parts, {}", F(long(&parts)), parts.len(), if over { "over the old clip" } else { "as a new clip" })),
                        Err(e) => crate::log::fault(format!("Cut not saved: {e}")),
                    }
                    Done::Cut(p, new.ok(), over)
                }
            };
            if !tell(d) {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------- drawing

/// The place between `a` (k = 0) and `b` (k = 1).
fn between(a: R, b: R, k: f32) -> R {
    let f = |a: f32, b: f32| a + (b - a) * k;
    r(f(a.x, b.x), f(a.y, b.y), f(a.w, b.w), f(a.h, b.h))
}

/// The height of the level line in the timeline `t`. 100 % uses the lower half, so there is room for 200 %.
fn wave_place(t: R, gain: f32, level: f32) -> f32 {
    t.bottom() - 6.0 - (t.h - 12.0) * (level * gain * 0.5).min(1.0)
}

/// The largest place in `area` for a picture with this shape.
fn fit(area: R, img: Option<&Img>) -> R {
    let ar = img.map_or(16.0 / 9.0, |i| i.w as f32 / i.h.max(1) as f32);
    let (w, h) = if area.w / area.h > ar { (area.h * ar, area.h) } else { (area.w, area.w / ar) };
    // Less than two pixels at the edges: the clip covers them.
    if area.w - w < 2.0 && area.h - h < 2.0 {
        return area;
    }
    r((area.x + (area.w - w) / 2.0).round(), (area.y + (area.h - h) / 2.0).round(), w.floor(), h.floor())
}

impl Ui {
    unsafe fn new(hwnd: HWND, s: Settings) -> windows::core::Result<Ui> {
        let (jt, jr) = channel();
        let (dt, dr) = channel();
        let h = hwnd.0 as isize;
        let wanted = Arc::new(AtomicU64::new(0));
        let (st, sr) = channel();
        let (dt2, w1, w2) = (dt.clone(), wanted.clone(), wanted.clone());
        let queue = Arc::new(Queue::default());
        for _ in 0..3 {
            let (q, d) = (queue.clone(), dt.clone());
            crate::go(move || thumbs(q, d, h));
        }
        let tell = dt.clone();
        crate::go(move || worker(jr, dt, h, w1));
        crate::go(move || worker(sr, dt2, h, w2));
        let mut ui = Ui {
            hwnd,
            g: Gfx::new()?,
            surf: None,
            scale: 1.0,
            w: 0.0,
            h: 0.0,
            clips: vec![],
            kept: s.clone(),
            s,
            state: 0,
            autostart: autostart_is_on(),
            update: update::State::Unknown,
            restart: false,
            closing: false,
            tell,
            view: View { page: Page::Library, clip: None },
            back: vec![],
            forward: vec![],
            mouse: (-1.0, -1.0),
            hits: vec![],
            focus: None,
            down: None,
            menu: None,
            in_menu: false,
            note: None,
            mo: Motion::new(!animations()),
            ticking: Cell::new(false),
            turn: 0,
            keep: false,
            grow: None,
            on_top: None,
            framed: false,
            calm: false,
            go_on: false,
            on_video: false,
            view_time: Instant::now(),
            picked: HashSet::new(),
            pick_from: None,
            confirm: None,
            limit_ask: None,
            forever: None,
            confirm_was: None,
            pill_now: Pill::Start,
            pill_old: Pill::Start.sign(0.0),
            pill_at: Instant::now(),
            spin: (0.0, Instant::now()),
            spin_on: false,
            pill_box: (R::default(), WHITE),
            pill_edge: (0.0, WHITE),
            pill_ink: INK,
            pill_at_x: (0.0, 0.0),
            filled: None,
            keys_bad: 0,
            record_bad: false,
            film: None,
            film_at: Instant::now(),
            filled_at: Instant::now(),
            trouble: None,
            gain: 1.0,
            parts: [(1.0, true); PARTS],
            has: vec![],
            one: 0.0,
            gain_from: (1.0, 0.0),
            wave_box: R::default(),
            saving: false,
            save_at: R::default(),
            part_stays: true,
            sharing: None,
            shared: None,
            sound_at: R::default(),
            queue,
            want: vec![],
            ahead: vec![],
            size: (0.0, 0.0),
            ghost: false,
            menu_was: None,
            note_was: None,
            focus_at: R::default(),
            view_at: R::default(),
            lib_frame: 0,
            listed: HashSet::new(),
            list_time: Instant::now(),
            shown: vec![],
            gone: vec![],
            dust: None,
            snip: None,
            undo: None,
            undo_was: false,
            dust_from: (Page::Library, 0.0),
            hold: None,
            pick_at: vec![],
            img_at: HashMap::new(),
            jumped: Instant::now(),
            pick_to: 0.0,
            pick_len: 0.0,
            pick_find: true,
            capture_key: None,
            key_ids: vec![],
            key_mouse: false,
            screens: vec![],
            devices: None,
            device_at: [R::default(); 2],
            encoders: None,
            encoder_at: R::default(),
            programs: vec![],
            games_at: R::default(),
            programs_at: R::default(),
            stats: HashMap::new(),
            stats_time: Instant::now(),
            stats_at: (Instant::now(), HashMap::new()),
            field: None,
            ink: Ink::default(),
            imgs: HashMap::new(),
            asked: HashSet::new(),
            query: String::new(),
            favs: HashSet::new(),
            favs_unread: true,
            fav_only: false,
            scroll: 0.0,
            scroll_to: 0.0,
            content: 0.0,
            player: None,
            strip: vec![],
            pieces: vec![],
            piece_nr: 0,
            steps: vec![],
            fade: None,
            look: (0.0, 1.0),
            seen: (0.0, 1.0),
            grab: (0.0, 0.0),
            pan_from: 0.0,
            drag_pos: None,
            full: None,
            moved: Instant::now(),
            loud: 80,
            jobs: jt,
            strips: st,
            wanted,
            done: dr,
            open_nr: 0,
            loaded_nr: 0,
            side: 0.0,
            fly: None,
            land: None,
            video_at: R::default(),
            last_pic: None,
            lib_scroll: (0.0, 0.0),
            filter_at: R::default(),
            game: String::new(),
            last_edit: None,
            asked_save: None,
            saved: None,
            wave: vec![],
            wave_was: vec![],
            wave_nr: 0,
        };
        ui.rescan();
        Ok(ui)
    }

    /// Note a place that can be clicked. True when the mouse is on it.
    fn hit(&mut self, b: R, a: Act) -> bool {
        // Things that fade out do not react.
        if self.ghost {
            return false;
        }
        self.hits.push((b, a.clone()));
        if (self.menu.is_some() || self.confirm.is_some()) && !self.in_menu {
            return false;
        }
        match &self.down {
            Some(d) => d.0 == a && b.has(self.mouse.0, self.mouse.1),
            None => b.has(self.mouse.0, self.mouse.1),
        }
    }

    fn is_down(&self, a: &Act) -> bool {
        self.down.as_ref().map_or(false, |d| d.0 == *a)
    }

    /// Note a place, and get its light: 0 = resting, 1 = under the mouse, more while pressed.
    fn lit(&mut self, b: R, a: &Act) -> f32 {
        let t = if !self.hit(b, a.clone()) {
            0.0
        } else if self.is_down(a) {
            1.7
        } else {
            1.0
        };
        self.mo.to(("lit", a, self.in_menu), 0.0, t, 28.0)
    }

    unsafe fn draw(&mut self, c: &Canvas) {
        self.hits.clear();
        // While the user changes the window size, everything follows at once.
        self.mo.snap = (self.w, self.h) != self.size;
        self.mo.calm = std::mem::take(&mut self.calm);
        self.mo.frame();
        self.on_top = None;
        if self.keep {
            self.keep = false;
            if self.mo.still || self.mo.snap {
                c.s.drop_old();
            } else {
                c.s.keep();
            }
        }
        self.size = (self.w, self.h);
        // The other clips move when most of the picture is dust.
        if self.dust.as_ref().map_or(true, |a| a.back || a.d.t > 0.66) {
            self.hold = None;
        }
        self.clamp_scroll();
        let v = self.mo.px(("scroll", self.turn), self.scroll_to, 38.0);
        self.scroll = (v * self.scale).round() / self.scale;
        // The new view comes in while the old picture fades.
        let k = self.mo.to(("turn", self.turn), 0.0, 1.0, TURN);
        #[cfg(test)]
        tests::FRAMES.with(|f| f.borrow_mut().push((Instant::now(), k)));
        if k >= 1.0 {
            c.s.drop_old();
        }
        let all = r(0.0, 0.0, self.w, self.h);

        if self.full.is_some() {
            c.clear(C(0, 1.0));
            self.viewer(c, all);
            c.old(all, 1.0 - k, 0.0);
            self.draw_note(c, all);
            self.draw_menu(c);
            self.draw_confirm(c, all);
            self.send_wants();
            return;
        }
        c.clear(FRAME);
        c.grain(all, 0.0, 0.32);
        let panel = r(GAP, TOP, self.w - 2.0 * GAP, self.h - TOP - GAP);

        // The main panel lies on the frame as its own layer.
        c.shadow(panel, BIG, 10.0, 0.6);
        c.fill(panel, BIG, PANEL);
        c.clip(panel, BIG);
        // The new view pushes the old one to the side.
        let far = 90.0 * self.side;
        c.moved(far * (1.0 - k), || match self.view.page {
            Page::Library => self.library(c, panel),
            Page::Viewer => self.viewer(c, panel),
            Page::Editor => self.editor(c, panel),
            Page::Settings => self.settings(c, panel),
            Page::Values => self.values(c, panel),
        });
        c.old(panel, (1.0 - 1.6 * k).max(0.0), -far * k);
        c.unclip();
        c.edge(panel, BIG, wa(0.14), wa(0.08));

        // What scrolled out of the panel must not get clicks.
        for h in &mut self.hits {
            let (y0, y1) = (h.0.y.max(panel.y), h.0.bottom().min(panel.bottom()));
            h.0 = r(h.0.x, y0, h.0.w, (y1 - y0).max(0.0));
        }
        self.hits.retain(|h| h.0.h > 0.0);
        c.s.grainy.set(true);
        self.title_bar(c, 1.0 - k);
        c.s.grainy.set(false);
        // The dust of a cut is part of the editor: it lies below the white frame of the timeline.
        match &self.dust {
            Some(a) if !a.clips.is_empty() => self.draw_dust(c),
            Some(_) if self.view.page != Page::Editor => self.dust = None,
            _ => {}
        }
        c.fill(r(0.0, BAR, self.w, 1.0), 0.0, wa(0.09));
        self.draw_note(c, panel);
        self.draw_menu(c);

        // The keyboard focus glides from element to element.
        let at = self.focus.as_ref().and_then(|f| self.hits.iter().find(|h| h.1 == *f)).map(|h| h.0);
        let a = self.mo.on("focus", at.is_some(), 34.0);
        if let Some(b) = at {
            self.focus_at = b;
        }
        if a > 0.0 {
            let b = self.focus_at;
            let b = r(self.mo.px("fx", b.x, 45.0), self.mo.px("fy", b.y, 45.0), self.mo.px("fw", b.w, 45.0), self.mo.px("fh", b.h, 45.0));
            c.ring(b.grow(1.5), SMALL + 1.5, wa(a), 1.5);
        }
        self.draw_confirm(c, all);
        // The picture on its way back from full screen.
        if let Some((b, rad)) = self.on_top {
            if let Some(i) = self.player.as_ref().and_then(|p| p.frame.as_ref()).or(self.last_pic.as_ref()) {
                c.image("video", i, b, rad);
            }
        }
        // A thin line around the whole window, like the one below the title bar. At the edges of the screen it is not necessary.
        if self.lined() {
            c.ring(all.grow(-0.5), 0.0, wa(LINE), 1.0);
        }
        self.send_wants();
    }

    /// Give the list of missing thumbnails to the workers. Those on the screen come first, from the top.
    fn send_wants(&mut self) {
        if self.want.is_empty() && self.ahead.is_empty() {
            return;
        }
        let mut l = self.queue.list.lock().unwrap();
        l.extend(self.want.drain(..).rev());
        self.ahead.drain(..).for_each(|p| l.push_front(p));
        drop(l);
        self.queue.bell.notify_all();
    }

    /// The surface of an element without an own shape: visible only under the mouse.
    unsafe fn glow(&self, c: &Canvas, b: R, rad: f32, k: f32) {
        if self.on_video {
            return c.fill(b, rad, wa(0.15 * k.min(1.0) + 0.08 * (k - 1.0).max(0.0)));
        }
        c.group(k, 0.0, 1.0, b, || c.tint(b, rad, HOVER + 0.05 * (k - 1.0).max(0.0)));
    }

    unsafe fn icon_button(&mut self, c: &Canvas, b: R, icon: &'static str, a: Act) {
        let k = self.lit(b, &a);
        if matches!(a, Act::Delete(_)) {
            c.fill(b, SMALL, C(0xff8f8a, 0.13 * k));
        } else {
            self.glow(c, b, SMALL, k);
        }
        // The trash is red.
        let col = if matches!(a, Act::Delete(_)) { mix(RED, C(0xff8f8a, 1.0), k) } else if self.on_video { mix(C(0xd8d8d8, 1.0), WHITE, k) } else { mix(SUB, WHITE, k) };
        c.group(1.0, 0.0, 1.0 - 0.14 * (k - 1.0).max(0.0), b, || c.icon(icon, b, 18.0, col));
    }

    /// A full icon without any button shape: play, pause, next. `on` shows the second icon.
    unsafe fn plain(&mut self, c: &Canvas, b: R, icons: (&'static str, &'static str), on: bool, size: f32, a: Act) {
        let k = self.lit(b, &a);
        let s = self.mo.on(("swap", &a), on, 34.0);
        let col = mix(C(0xc4c4c4, 1.0), WHITE, k);
        let z = 1.0 + 0.10 * k.min(1.0) - 0.22 * (k - 1.0).max(0.0);
        c.group(1.0 - s, 0.0, z * (1.0 - 0.35 * s), b, || c.icon_fill(icons.0, b, size, col));
        c.group(s, 0.0, z * (0.65 + 0.35 * s), b, || c.icon_fill(icons.1, b, size, col));
    }

    /// The play sign on a picture.
    unsafe fn play_sign(&mut self, c: &Canvas, v: R, rad: f32, size: f32, k: f32) {
        c.fill(v, rad, C(0, 0.38 * k));
        c.group(k, 0.0, 0.8 + 0.2 * k, v, || c.icon_fill(icons::PLAYER_PLAY_FILLED, v, size, WHITE));
    }

    /// The favorite sign: a full white star when it is on.
    unsafe fn star(&mut self, c: &Canvas, b: R, on: bool, a: Act) {
        let k = self.mo.on(("star", &a), on, 36.0);
        self.icon_button(c, b, icons::STAR, a);
        c.group(k, 0.0, 0.5 + 0.5 * k, b, || c.icon_full(icons::STAR, b, 18.0, WHITE));
    }

    unsafe fn button(&mut self, c: &Canvas, b: R, icon: Option<&'static str>, text: &str, a: Act, white: bool) {
        self.press(c, b, icon, text, a, if white { Face::White } else { Face::Flat });
    }

    /// Red is for errors and for delete.
    unsafe fn red_button(&mut self, c: &Canvas, b: R, icon: Option<&'static str>, text: &str, a: Act) {
        self.press(c, b, icon, text, a, Face::Red);
    }

    unsafe fn press(&mut self, c: &Canvas, b: R, icon: Option<&'static str>, text: &str, a: Act, face: Face) {
        let k = self.lit(b, &a);
        // A pressed button goes in a little.
        c.group(1.0, 0.0, 1.0 - 0.06 * (k - 1.0).max(0.0), b, || {
            match face {
                Face::Flat => c.flat(b, SMALL, k),
                Face::White => c.fill(b, SMALL, mix(mix(C(0xe6e6e6, 1.0), WHITE, k), C(0xc4c4c4, 1.0), (k - 1.0) * 1.4)),
                Face::Red => c.fill(b, SMALL, mix(RED, C(0xff8f8a, 1.0), k)),
            }
            let fg = if face == Face::Flat { TEXT } else { INK };
            let tw = if text.is_empty() { 0.0 } else { c.g.text_width(text, 13.0, true) };
            let iw = if icon.is_some() { Canvas::icon_size(13.0) } else { 0.0 };
            let gap = if tw > 0.0 && iw > 0.0 { 7.0 } else { 0.0 };
            let x = b.x + (b.w - tw - iw - gap) / 2.0;
            if let Some(i) = icon {
                c.icon_text(i, r(x, b.y, iw, b.h), 13.0, true, fg);
            }
            c.text(text, r(x + iw + gap, b.y - 0.5, tw + 2.0, b.h), 13.0, true, Al::L, fg);
        });
    }

    /// A place on a line, as a part of its length. When the line itself changes its length, the place moves with it.
    fn share(&mut self, key: impl Hash, part: f32, ms: f32) -> f32 {
        self.mo.px(key, part.within(0.0, 1.0) * 1000.0, ms) / 1000.0
    }

    /// A thin line that shows a value, with a round handle.
    unsafe fn slider(&mut self, c: &Canvas, t: R, part: f32, room: f32, a: Act, ms: f32) {
        let x = t.x + t.w * self.share(("slide", &a), part, ms);
        if self.on_video {
            c.fill(t, t.h / 2.0, wa(0.28));
        } else {
            c.fill(t, t.h / 2.0, wa(0.13));
        }
        c.fill(r(t.x, t.y, (x - t.x).max(0.0), t.h), t.h / 2.0, WHITE);
        let k = self.lit(r(t.x - room, t.y + t.h / 2.0 - 17.0, t.w + 2.0 * room, 34.0), &a);
        c.dot(x, t.y + t.h / 2.0, 6.0 + 1.2 * k, WHITE);
    }

    /// We draw the line around the window. Not at the edges of the screen, and not when Windows draws it.
    unsafe fn lined(&self) -> bool {
        self.hwnd.is_invalid() || !(self.framed || IsZoomed(self.hwnd).as_bool())
    }

    unsafe fn title_bar(&mut self, c: &Canvas, old: f32) {
        let y = (BAR - 30.0) / 2.0;
        let left = self.views(c, y);

        let edge = self.lined() as u32 as f32;
        // Windows' own signs for minimize, maximize and close.
        let max = !self.hwnd.is_invalid() && IsZoomed(self.hwnd).as_bool();
        for (i, (g, a)) in [('\u{e8bb}', Act::Close), (if max { '\u{e923}' } else { '\u{e922}' }, Act::Max), ('\u{e921}', Act::Min)].into_iter().enumerate() {
            let b = r(self.w - 46.0 * (i + 1) as f32, 0.0, 46.0, BAR);
            let k = self.lit(b, &a).min(1.0);
            // The colour ends inside the outlines, at a full pixel. So the outlines keep their grey.
            let (up, down) = (|v: f32| (v * self.scale).ceil() / self.scale, |v: f32| (v * self.scale).floor() / self.scale);
            let (top, bottom) = (up(edge), down(BAR));
            let end = if i == 0 { down(self.w - edge) } else { b.right() };
            c.fill(r(b.x, top, end - b.x, bottom - top), 0.0, C(if a == Act::Close { 0xc42b1c } else { mix(FRAME, WHITE, HOVER).0 }, k));
            c.native_glyph(g, b, mix(C(0xd0d0d0, 1.0), WHITE, k));
        }

        // Save button: a white pill with the same height and text as the three views. Its sign shows what the recorder does.
        let what = self.pill();
        if what != self.pill_now {
            self.pill_old = self.pill_sign();
            (self.pill_now, self.pill_at) = (what, Instant::now());
        }
        // A clip can only be as long as the time since the start.
        let filled = self.fill_now().filter(|_| matches!(what, Pill::Save | Pill::Key));
        // A hotkey in a game must not redraw the whole window for half a second
        // when the check mark comes and again when it goes.
        let still = self.mo.still;
        self.mo.still |= !self.hwnd.is_invalid() && GetForegroundWindow() != self.hwnd;
        let part = filled.map_or(1.0, |f| f as f32 / 1000.0 / self.s.clip_seconds.max(1) as f32);
        // After the start it follows the time directly. A spring behind a moving target never rests, and the window would paint all the time.
        let ms = if filled.is_none() { 34.0 } else if self.pill_at.elapsed().as_secs_f32() < 0.5 { 60.0 } else { 0.0 };
        let part = self.share("fill", part, ms);
        let short = filled.map(|f| format!("Save {}", clock((f / 1000) as f64)));
        let label = match what {
            _ if short.is_some() => short.as_deref().unwrap(),
            Pill::Key => "Save clip",
            Pill::DiskFull => "Disk full",
            Pill::NoFolder => "No folder",
            Pill::Start => "Start",
            Pill::Paused => "Resume",
            Pill::NoGame => "No game",
            Pill::Wait => "Starting",
            Pill::Save => "Save clip",
            Pill::Saving => "Saving",
            Pill::Saved => "Saved",
            Pill::Failed => "Not saved",
            Pill::Broken => "No picture",
        };
        let w = c.g.text_width(label, 13.0, true) + 45.0;
        let b = r(self.w - 138.0 - 12.0 - w, y, w, 30.0);
        let k = self.lit(b, &Act::Save);
        let w = self.mo.px("save", b.w, 40.0);
        let q = r(b.right() - w, b.y, w, b.h);
        let bad = self.mo.on("pillbad", matches!(what, Pill::Failed | Pill::Broken | Pill::DiskFull | Pill::NoFolder), 40.0);
        let dim = self.mo.on("pilldim", matches!(what, Pill::Start | Pill::Paused | Pill::NoGame | Pill::Wait), 36.0);
        let new = self.mo.to(("pill", what, filled.is_some()), 0.0, 1.0, 40.0);
        let ink = self.mo.on("pillink", what == Pill::Key, 40.0);
        self.pill_ink = mix(INK, C(0xd9281f, 1.0), ink);
        let col = mix(mix(mix(C(0xe8e8e8, 1.0), WHITE, k), mix(C(0x858585, 1.0), C(0xa4a4a4, 1.0), k), dim), RED, bad);
        let icon = r(q.x + 7.0, q.y + 4.0, 23.0, 22.0);
        self.pill_box = (icon, col);
        let rest = mix(C(0x858585, 1.0), C(0xa4a4a4, 1.0), k);
        self.pill_edge = (q.x + q.w * part, rest);
        self.pill_at_x = (q.x, q.w);
        c.group(1.0, 0.0, 1.0 - 0.06 * (k - 1.0).max(0.0), q, || {
            c.ring(q.grow(1.5), SMALL + 1.5, wa(0.16 * k.min(1.0)), 3.0);
            c.fill(q, SMALL, col);
            if part < 1.0 {
                let x = self.pill_edge.0;
                c.clip(q, SMALL);
                c.fill(r(x, q.y, q.right() - x, q.h), 0.0, rest);
                c.unclip();
            }
            self.draw_sign(c);
            c.group(new, 7.0 * (1.0 - new), 1.0, q, || {
                c.text(label, r(q.x + 34.0, q.y - 0.5, b.w - 38.0, 30.0), 13.0, true, Al::L, INK);
            });
        });
        if self.pill_at.elapsed().as_secs_f32() < 0.5 && !self.mo.still {
            self.mo.busy = true;
        }
        self.mo.still = still;

        // The hotkey does not work: the text beside the button leads to the setting.
        let on = what == Pill::Key;
        let a = self.mo.on("keybad", on, 36.0);
        let mut free = b.x - 16.0;
        if a > 0.0 {
            let t = format!("{} in use", self.bad_key().map_or(self.s.hotkey_name(), |i| self.s.keys()[i].name()));
            let tw = c.g.text_width(&t, 13.0, true) + 20.0;
            let q = r(b.x - 6.0 - tw, y, tw, 30.0);
            let was = std::mem::replace(&mut self.ghost, !on);
            let k = self.lit(q, &Act::FixKey);
            self.ghost = was;
            c.group(a, 0.0, 1.0, r(q.x + 14.0 * (1.0 - a), q.y, q.w, q.h), || {
                c.fill(q, SMALL, C(0xff8f8a, 0.13 * k));
                c.text(&t, r(q.x, q.y - 0.5, q.w, q.h), 13.0, true, Al::C, mix(RED, C(0xff8f8a, 1.0), k));
            });
            free -= tw * a;
        }

        // Start or stop a recording. The time runs in the button.
        let on = matches!(self.state, 2 | 4);
        let a = self.mo.on("record", on, 36.0);
        if a > 0.0 {
            let film = self.film_now();
            let t = film.map_or("Record".to_string(), |ms| clock((ms / 1000) as f64));
            // All digits get the same room, so the row does not shake.
            let wide: String = t.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
            let w = self.mo.px("recordw", c.g.text_width(&wide, 13.0, true) + 45.0, 40.0);
            let q = r(free - w, y, w, 30.0);
            let was = std::mem::replace(&mut self.ghost, !on);
            c.group(a, 0.0, 1.0, r(q.x + 14.0 * (1.0 - a), q.y, q.w, q.h), || {
                self.button(c, q, Some(if film.is_some() { icons::PLAYER_STOP } else { icons::PLAYER_RECORD }), &t, Act::Record, false);
                // A white line: this goes on until the user stops it.
                c.ring(q.grow(-0.5), SMALL - 0.5, wa(0.75 * self.mo.on("filming", film.is_some(), 36.0)), 1.0);
            });
            self.ghost = was;
            free -= (w + 10.0) * a;
        }

        // A new version: a button on each page, until it is here.
        let on = self.update.version().is_some();
        let a = self.mo.on("update", on, 36.0);
        if a > 0.0 {
            let t = match &self.update {
                update::State::Loading(_, x) => format!("{} %", (x * 100.0) as u32),
                _ => "Update".to_string(),
            };
            // One width for both texts, so the row does not move.
            let w = c.g.text_width("Update", 13.0, true) + 45.0;
            let q = r(free - w, y, w, 30.0);
            let was = std::mem::replace(&mut self.ghost, !on);
            c.group(a, 0.0, 1.0, r(q.x + 14.0 * (1.0 - a), q.y, q.w, q.h), || self.button(c, q, Some(icons::DOWNLOAD), &t, Act::Update, false));
            self.ghost = was;
            free -= (w + 10.0) * a;
        }

        // The middle belongs to the page.
        let (lo, hi) = (left + 12.0, free);
        match self.view.page {
            Page::Library => {
                let w = (hi - lo).min(400.0);
                let x = ((self.w - w) / 2.0).within(lo, (hi - w).max(lo));
                self.star(c, r(x + w - 66.0, y, 32.0, 30.0), self.fav_only, Act::FavOnly);
                let q = r(x + w - 32.0, y, 32.0, 30.0);
                self.filter_at = q;
                self.icon_button(c, q, icons::ADJUSTMENTS_HORIZONTAL, Act::SortMenu);
                // A white dot: the library does not show everything in the normal order.
                let on = self.mo.on("filtered", self.s.sort != 0 || !self.game.is_empty(), 36.0);
                c.dot(q.right() - 6.0, q.y + 7.0, 3.0 * on, WHITE);
                let b = r(x, y, w - 74.0, 30.0);
                let typing = matches!(self.field, Some((_, Field::Search)));
                let k = self.lit(b, &Act::Search).min(1.0);
                let t = self.mo.on("typing", typing, 36.0);
                c.sunk(b, SMALL);
                c.ring(b.grow(-0.5), SMALL - 0.5, wa((0.2 * k).max(0.45 * t)), 1.0);
                let (words, col) = if self.query.is_empty() { (self.game_name().map_or("Search".to_string(), |g| format!("Search {g}")), SUB) } else { (self.query.clone(), TEXT) };
                c.icon_text(icons::SEARCH, r(b.x + 10.0, b.y, 28.0, 30.0), 13.0, false, mix(col, TEXT, t));
                if typing {
                    self.input(c, b, r(b.x + 33.0, b.y, b.w - 64.0, 30.0), (13.0, false, false), "Search", "");
                } else {
                    c.text(&words, r(b.x + 33.0, b.y - 0.5, b.w - 64.0, 30.0), 13.0, false, Al::L, col);
                }
                let empty = self.query.is_empty() && self.game.is_empty();
                let a = self.mo.on("clear", !empty, 36.0);
                if a > 0.0 {
                    let was = std::mem::replace(&mut self.ghost, empty);
                    let q = r(b.right() - 28.0, b.y + 2.0, 26.0, 26.0);
                    c.group(a, 0.0, 0.7 + 0.3 * a, q, || self.icon_button(c, q, icons::X, Act::ClearSearch));
                    self.ghost = was;
                }
            }
            Page::Editor | Page::Viewer => {
                if let Some(cl) = self.view.clip.as_ref().and_then(|p| self.clips.iter().find(|x| x.path == *p)).cloned() {
                    let typing = matches!(self.field, Some((_, Field::Rename)));
                    let name = if typing { String::from_utf16_lossy(&self.ink.text) } else { title(&cl) };
                    let w = (c.g.text_width(&name, 13.0, true) + 24.0).max(if typing { 90.0 } else { 0.0 }).min((hi - lo).max(60.0));
                    let b = r(((self.w - w) / 2.0).within(lo, (hi - w).max(lo)), y, w, 30.0);
                    let k = self.lit(b, &Act::Rename(cl.path.clone()));
                    let t = self.mo.on(("naming", self.turn), typing, 36.0);
                    let w = self.mo.px(("name", self.turn), b.w, 36.0);
                    let q = r(b.x + (b.w - w) / 2.0, b.y, w, b.h);
                    self.glow(c, q, SMALL, k);
                    c.fill(q, SMALL, C(WELL.0, t));
                    c.ring(q.grow(-0.5), SMALL - 0.5, wa(0.45 * t), 1.0);
                    if typing {
                        self.input(c, b, r(b.x + 8.0, b.y, b.w - 16.0, 30.0), (13.0, true, true), "Name", "");
                    } else {
                        c.text(&title(&cl), r(b.x + 8.0, b.y - 0.5, b.w - 16.0, 30.0), 13.0, true, Al::C, TEXT);
                    }
                }
            }
            Page::Settings | Page::Values => {}
        }
        c.old(r(lo - 6.0, 0.0, (hi - lo + 12.0).max(0.0), BAR), old, 0.0);
    }

    fn pill(&self) -> Pill {
        match (self.state, self.saved) {
            (_, Some((ok, t))) if t.elapsed().as_secs_f32() < 2.0 => if ok { Pill::Saved } else { Pill::Failed },
            _ if self.asked_save.is_some() => Pill::Saving,
            (0, _) => Pill::Start,
            (2, _) => self.trouble.unwrap_or(Pill::Save),
            (3, _) => Pill::Broken,
            (4, _) => Pill::Paused,
            (crate::app::WAITS, _) => Pill::NoGame,
            _ => Pill::Wait,
        }
    }

    /// The sign as it is now, also in the middle of a change.
    fn pill_sign(&self) -> Sign {
        let (new, now) = (self.pill_now.sign(self.spin.0), self.pill_at.elapsed().as_secs_f32());
        let ease = |t: f32| { let t = t.within(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
        let blend = |a: Sign, b: Sign, k: f32| {
            let mut v = a.0;
            for (x, y) in v.iter_mut().flatten().zip(b.0.iter().flatten()) {
                *x += (y - *x) * k;
            }
            (v, a.1 + (b.1 - a.1) * k)
        };
        if self.mo.still || now > 0.45 {
            return new;
        }
        let lines = |s: Pill| s.speed() == 0.0 && !matches!(s, Pill::Start | Pill::Paused | Pill::NoGame);
        // To a check mark or an x: the balls come together in the middle, then the lines grow out of it.
        let middle = ([[0.0; 4]; 4], 4.6);
        if lines(self.pill_now) || self.pill_old.1 < 2.5 {
            if now < 0.18 { blend(self.pill_old, middle, ease(now / 0.18)) } else { blend(middle, new, ease((now - 0.18) / 0.24)) }
        } else {
            blend(self.pill_old, new, ease(now / 0.34))
        }
    }

    /// The first key that another program has.
    fn bad_key(&self) -> Option<usize> {
        (0..self.s.keys().len()).find(|i| self.keys_bad >> i & 1 == 1)
    }

    /// How long the recording is now, in ms.
    fn film_now(&self) -> Option<u32> {
        let more = if self.mo.still { 0 } else { self.film_at.elapsed().as_millis().min(1100) as u32 };
        self.film.map(|f| f + more)
    }

    /// ms in the buffer now. The recorder answers once per second, and between two answers the time goes on.
    fn fill_now(&self) -> Option<u32> {
        let more = if self.mo.still { 0 } else { self.filled_at.elapsed().as_millis().min(1100) as u32 };
        self.filled.map(|f| (f + more).min(self.s.clip_seconds * 1000))
    }

    unsafe fn draw_sign(&mut self, c: &Canvas) {
        let dt = self.spin.1.elapsed().as_secs_f32().min(0.1);
        self.spin = (if self.mo.still { 0.6 } else { (self.spin.0 + dt * self.pill_now.speed()) % std::f32::consts::TAU }, Instant::now());
        let (v, w) = self.pill_sign();
        let b = self.pill_box.0;
        let (x, y) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
        for l in v {
            if (l[0] - l[2]).abs() + (l[1] - l[3]).abs() < 0.2 {
                c.dot(x + l[0], y + l[1], w / 2.0, self.pill_ink);
            } else {
                c.line(&[(x + l[0], y + l[1]), (x + l[2], y + l[3])], self.pill_ink, w);
            }
        }
    }

    /// The balls turn only while the user works with this window. In a game it must cost nothing.
    unsafe fn spins(&self) -> bool {
        self.pill_now.speed() > 0.0 && !self.mo.still && self.full.is_none() && GetForegroundWindow() == self.hwnd
    }

    /// Only the sign: a small part of the window, so this is much less work than a complete picture.
    unsafe fn spin_step(&mut self) {
        if !self.spins() {
            self.spin_on = false;
            let _ = KillTimer(self.hwnd, 3);
            return;
        }
        if self.mo.busy || self.confirm_was.is_some() {
            return;
        }
        // The white part grows. A new picture only when it is one pixel larger: some per second.
        if let (Some(f), Pill::Save | Pill::Key) = (self.fill_now(), self.pill_now) {
            let (x, w) = self.pill_at_x;
            let edge = x + w * f as f32 / 1000.0 / self.s.clip_seconds.max(1) as f32;
            if (edge - self.pill_edge.0) * self.scale >= 1.0 {
                self.redraw();
                return;
            }
        }
        let Some(s) = self.surf.take() else { return };
        let g = &*(&self.g as *const Gfx);
        s.rt.BeginDraw();
        let c = s.canvas(g);
        let b = self.pill_box.0;
        c.fill(b, 0.0, self.pill_box.1);
        let x = self.pill_edge.0.max(b.x);
        if x < b.right() {
            c.fill(r(x, b.y, b.right() - x, b.h), 0.0, self.pill_edge.1);
        }
        self.draw_sign(&c);
        if s.rt.EndDraw(None, None).is_ok() {
            self.surf = Some(s);
        } else {
            self.redraw();
        }
    }

    /// The three views. They are in the title bar.
    /// Returns the right end.
    unsafe fn views(&mut self, c: &Canvas, y: f32) -> f32 {
        let mut x = GAP;
        let mut list = vec![];
        for (icon, text, page) in [(icons::MOVIE, "Library", Page::Library), (icons::SCISSORS, "Editor", Page::Editor), (icons::SETTINGS, "Settings", Page::Settings)] {
            let on = self.view.page == page || (page == Page::Library && self.view.page == Page::Viewer) || (page == Page::Settings && self.view.page == Page::Values);
            let tw = c.g.text_width(text, 13.0, true);
            let b = r(x, y, 45.0 + tw, 30.0);
            let k = self.lit(b, &Act::Go(page));
            let s = self.mo.on(("view", page), on, 34.0);
            self.glow(c, b, SMALL, k * (1.0 - s));
            if on {
                // The mark glides to the open view.
                self.view_at = b;
            }
            list.push((icon, text, tw, b, k.max(s)));
            x += b.w + 4.0;
        }
        let m = r(self.mo.px("viewx", self.view_at.x, 36.0), y, self.mo.px("vieww", self.view_at.w, 36.0), 30.0);
        c.flat(m, SMALL, CHOSEN);
        for (icon, text, tw, b, k) in list {
            let col = mix(SUB, WHITE, k);
            c.icon_text(icon, r(b.x + 10.0, b.y, 17.0, 30.0), 13.0, true, col);
            c.text(text, r(b.x + 34.0, b.y - 0.5, tw + 2.0, 30.0), 13.0, true, Al::L, col);
        }
        x
    }

    /// Clips in the order of the library.
    fn sorted(&self, mut v: Vec<Clip>) -> Vec<Clip> {
        // `clips` has the newest first. The sorts keep that order for equal values.
        match self.s.sort {
            1 => v.reverse(),
            2 => order::sort(&mut v, |a, b| b.len.unwrap_or(0.0).total_cmp(&a.len.unwrap_or(0.0)).is_lt()),
            3 => order::sort(&mut v, |a, b| b.bytes < a.bytes),
            4 => {
                let names: Vec<String> = v.iter().map(|c| c.name().to_lowercase()).collect();
                order::apply(&mut v, &order::places(names.len(), &|a, b| names[a] < names[b]));
            }
            _ => {}
        }
        v
    }

    fn found(&self) -> Vec<Clip> {
        let q = self.query.to_lowercase();
        let words: Vec<&str> = q.split_whitespace().collect();
        // All words must be in the name, the game or the day. "cs2" finds "Counter-Strike 2".
        let fits = |c: &Clip| {
            let g = c.game.as_deref().unwrap_or("");
            let hay = format!("{} {} {g} {} {}", title(c), c.name(), games::key(g), day_name(c.time)).to_lowercase();
            let short = short_name(g);
            words.iter().all(|w| hay.contains(w) || short == *w)
        };
        let game = |c: &Clip| self.game.is_empty() || c.game.as_deref().map_or(false, |g| games::key(g) == self.game);
        self.sorted(self.clips.iter().filter(|c| (!self.fav_only || self.favs.contains(&c.path)) && game(c) && fits(c)).cloned().collect())
    }

    /// All games in the library: key, name, number of clips. The game with the most clips is first.
    fn games(&self) -> Vec<(String, String, usize)> {
        let mut v: Vec<(String, String, usize)> = vec![];
        for g in self.clips.iter().filter_map(|c| c.game.as_ref()) {
            let k = games::key(g);
            match v.iter_mut().find(|x| x.0 == k) {
                Some(x) => x.2 += 1,
                None => v.push((k, g.clone(), 1)),
            }
        }
        // Clips without a game are at the end.
        order::sort(&mut v, |a, b| (a.1 == games::DESKTOP, b.2, &a.1) < (b.1 == games::DESKTOP, a.2, &b.1));
        v
    }

    fn game_name(&self) -> Option<String> {
        self.games().into_iter().find(|g| g.0 == self.game).map(|g| g.1)
    }

    unsafe fn empty(&mut self, c: &Canvas, p: R, icon: &'static str, big: &str, small: &str) {
        let (mx, my) = (p.x + p.w / 2.0, p.y + p.h / 2.0 - 20.0);
        let b = r(mx - 34.0, my - 62.0, 68.0, 68.0);
        let k = self.mo.to(("empty", big), 0.0, 1.0, 50.0);
        c.group(k, 10.0 * (1.0 - k), 1.0, b, || {
            c.flat(b, BIG, 0.0);
            c.icon(icon, b, 28.0, TEXT);
            c.text(big, r(p.x, my + 22.0, p.w, 26.0), 16.0, true, Al::C, TEXT);
            c.text(small, r(p.x, my + 47.0, p.w, 22.0), 13.0, false, Al::C, SUB);
        });
    }

    /// The place of a clip in the list. For a moment after a delete it is the old place.
    fn slot(&self, p: &Path, i: usize) -> usize {
        self.hold.as_ref().and_then(|h| h.get(p)).copied().unwrap_or(i)
    }

    /// Take pictures of these clips as they are on the screen now. `dust` starts with them after the delete.
    unsafe fn pictures(&mut self, list: &[PathBuf]) -> Vec<(PathBuf, Piece)> {
        let mut out = vec![];
        if self.mo.still || self.full.is_some() {
            return out;
        }
        self.dust_from = (self.view.page, self.scroll);
        let g = &*(&self.g as *const Gfx);
        let k = self.scale;
        let mut add = |p: &PathBuf, b: R, got: Option<(Vec<u8>, usize, usize)>| {
            if let Some((px, w, h)) = got {
                out.push((p.clone(), Piece { px, w, h, x: (b.x * k).round(), y: (b.y * k).round() }));
            }
        };
        let (still, ghost) = (std::mem::replace(&mut self.mo.still, true), std::mem::replace(&mut self.ghost, true));
        match self.view.page {
            Page::Library => {
                let top = TOP - self.scroll;
                for (clip, b) in self.shown.clone().iter().filter(|x| list.contains(&x.0.path)) {
                    let got = g.picture(b.w, b.h, k, |c| self.card(c, r(0.0, 0.0, b.w, b.h), clip));
                    add(&clip.path, r(b.x, top + b.y, b.w, b.h), got);
                }
            }
            Page::Viewer | Page::Editor => {
                for p in list {
                    let v = self.video_at;
                    if let (true, Some(i)) = (self.view.clip.as_ref() == Some(p), self.player.as_ref().and_then(|p| p.frame.as_ref()).or(self.last_pic.as_ref())) {
                        add(p, v, g.picture(v.w, v.h, k, |c| c.image("video", i, r(0.0, 0.0, v.w, v.h), BIG)));
                    }
                    if self.view.page == Page::Editor && self.s.column {
                        if let (Some((_, t)), Some(i)) = (self.pick_at.iter().find(|x| x.0 == *p), self.imgs.get(p)) {
                            add(p, *t, g.picture(t.w, t.h, k, |c| c.image("thumb", i, r(0.0, 0.0, t.w, t.h), SMALL)));
                        }
                    }
                }
            }
            _ => {}
        }
        (self.mo.still, self.ghost) = (still, ghost);
        out
    }

    /// The clips are gone: their pictures turn to dust. `order` is the list as it was.
    unsafe fn to_dust(&mut self, pieces: Vec<(PathBuf, Piece)>, order: &[Clip]) {
        if pieces.is_empty() {
            return;
        }
        self.shown.retain(|s| !pieces.iter().any(|p| p.0 == s.0.path));
        let k = self.scale;
        let keep = r(GAP * k, TOP * k, (self.w - 2.0 * GAP) * k, (self.h - TOP - GAP) * k);
        let win = (self.w * k, self.h * k);
        let (page, scroll) = self.dust_from;
        let clips = pieces.iter().map(|p| p.0.clone()).collect();
        self.dust = Dust::new(pieces.into_iter().map(|p| p.1).collect(), win, keep, k).map(|d| Ash { d, clips, size: (self.w, self.h), page, scroll, back: false });
        self.hold = self.dust.is_some().then(|| order.iter().enumerate().map(|(i, c)| (c.path.clone(), i)).collect());
        self.redraw();
    }

    /// The cut is on the disk. Call this while the timeline still shows the old clip.
    unsafe fn cut_off(&mut self) {
        let (t, len) = (self.wave_box, self.length());
        if self.mo.still || self.full.is_some() || !self.is_cut() || len <= 0.0 || t.w <= 0.0 || self.seen.1 - self.seen.0 < 0.999 {
            return;
        }
        let (g, k, n) = (&*(&self.g as *const Gfx), self.scale, STRIP as f32);
        let Some((px, w, h)) = g.picture(t.w, t.h, k, |c| {
            for (i, (old, new, _)) in self.strip.iter().enumerate() {
                if let Some(im) = new.as_ref().or(old.as_ref()) {
                    let x = t.w * i as f32 / n;
                    c.image(&format!("s{i}"), im, r(x, 0.0, (t.w / n + 0.5).min(t.w - x), t.h), 0.0);
                }
            }
        }) else {
            return;
        };
        // The parts that stay, and what is between them.
        let kept = self.kept();
        let place = |t: f64| ((t / len).within(0.0, 1.0) * w as f64).round() as usize;
        let part = |x0: usize, x1: usize| {
            let mut v = vec![];
            for l in px.chunks_exact(w * 4) {
                v.extend_from_slice(&l[x0 * 4..x1 * 4]);
            }
            v
        };
        let (mut pieces, mut rest) = (vec![], vec![]);
        let mut gone = |x: usize, a: usize| {
            if a > x + 1 {
                pieces.push(Piece { px: part(x, a), w: a - x, h, x: (t.x * k).round() + x as f32, y: (t.y * k).round() });
            }
        };
        let (mut x, mut now, all) = (0, 0.0, long(&kept));
        for p in &kept {
            let (a, b) = (place(p.0), place(p.1));
            if b <= a + 1 {
                return;
            }
            gone(x, a);
            let to = now;
            now += p.1 - p.0;
            rest.push(Rest { px: part(a, b), w: b - a, from: (a as f32 / w as f32, b as f32 / w as f32), to: ((to / all) as f32, (now / all) as f32) });
            x = b;
        }
        gone(x, w);
        if pieces.is_empty() {
            return;
        }
        let all = r(0.0, 0.0, self.w * k, self.h * k);
        self.dust = Dust::new(pieces, (all.w, all.h), all, k).map(|d| Ash { d, clips: vec![], size: (self.w, self.h), page: Page::Editor, scroll: 0.0, back: false });
        self.snip = Some(Snip { rest, h, t: 0.0 });
        self.redraw();
    }

    unsafe fn draw_dust(&mut self, c: &Canvas) {
        let dt = self.mo.step();
        let Some(a) = &mut self.dust else { return };
        let other = a.back && a.page != self.view.page;
        if a.size != (self.w, self.h) || self.mo.still || other {
            self.dust = None;
            return;
        }
        if a.back {
            if !a.d.back(dt) {
                self.dust = None;
                return;
            }
        } else {
            a.d.t += dt;
            if a.d.ends() {
                a.d.rest();
                // Nobody can ask for it any more.
                if self.note.is_none() {
                    self.dust = None;
                }
                return;
            }
        }
        let k = a.d.shown();
        c.group(k, 0.0, 1.0, r(0.0, 0.0, self.w, self.h), || a.d.draw(c));
        self.mo.busy = true;
    }

    /// A clip that comes back is not visible before its picture is complete.
    fn hidden(&self, p: &Path) -> bool {
        self.dust.as_ref().map_or(false, |a| a.back && a.d.t > 0.0 && a.clips.iter().any(|c| c == p))
    }

    /// "Undo" after a delete: the files come back, and their dust flies together again.
    unsafe fn undo(&mut self) {
        let Some(u) = self.undo.take() else { return };
        // The same place as before, when the user did not go anywhere else.
        let here = self.view == u.then;
        let back = media::restore(&u.files);
        // The place now of a clip that had this one.
        let now = |p: &PathBuf| u.files.iter().zip(&back).find(|x| x.0 .0 == *p).and_then(|x| x.1.clone());
        // With the old names?
        let ok = u.files.iter().zip(&back).all(|(f, b)| b.as_ref() == Some(&f.0));
        let favs: Vec<PathBuf> = u.favs.iter().filter_map(now).collect();
        let starred = favs.is_empty() || self.set_favs(&mut |f| f.extend(favs.iter().cloned()));
        self.rescan();
        self.hold = None;
        if starred {
            self.note = None;
        }
        // The clip that was open. It can be one that was not deleted.
        let mut view = u.view.clone();
        view.clip = view.clip.and_then(|p| now(&p).or(Some(p).filter(|p| !u.files.iter().any(|f| f.0 == *p) && p.exists())));
        if here && view.clip.is_some() && view != self.view {
            self.show(view);
            if let Some(p) = &self.player {
                p.seek(u.pos);
            }
        }
        let list = self.view.page != Page::Library || self.dust.as_ref().map_or(false, |a| a.scroll == self.scroll);
        match &mut self.dust {
            Some(a) if here && ok && list && !a.clips.is_empty() && a.clips.iter().all(|p| p.exists()) && a.page == self.view.page => a.back = true,
            _ => self.dust = None,
        }
        if back.contains(&None) {
            self.fail("Not restored");
        }
        self.animate();
        self.redraw();
    }

    unsafe fn library(&mut self, c: &Canvas, p: R) {
        if self.s.sort == 2 {
            // This order needs the length of all clips, also of those that are not on the screen.
            for p in self.clips.iter().filter(|c| c.len.is_none()).map(|c| c.path.clone()).collect::<Vec<_>>() {
                self.ask_thumb(&p, false);
            }
        }
        // The first picture of this view comes complete. After that, new cards fade in.
        let fresh = self.lib_frame + 1 < self.mo.number();
        self.lib_frame = self.mo.number();
        if fresh {
            self.shown.clear();
            self.gone.clear();
        }
        let clips = self.found();
        let have: HashSet<&PathBuf> = clips.iter().map(|c| &c.path).collect();
        // A filter went off, or a clip is new: these cards come in like the first ones. Cards that only scroll into view do not.
        if clips.len() != self.listed.len() || clips.iter().any(|c| !self.listed.contains(&c.path)) {
            if !fresh && clips.iter().any(|c| !self.listed.contains(&c.path)) {
                self.list_time = Instant::now();
            }
            self.listed = clips.iter().map(|c| c.path.clone()).collect();
        }
        let coming = self.is_new() || self.list_time.elapsed().as_secs_f32() < 0.25;
        let was = std::mem::take(&mut self.shown);
        self.gone.retain(|g| !have.contains(&g.0.path));
        for o in was {
            if !have.contains(&o.0.path) && !self.mo.still {
                self.gone.push(o);
            }
        }

        let (pad, gap) = (20.0, 16.0);
        let inner = p.w - 2.0 * pad;
        let cols = ((inner + gap) / (232.0 + gap)).floor().max(1.0);
        let cw = ((inner + gap) / cols - gap).floor();
        let ch = (cw * 9.0 / 16.0).round();
        let zero = p.y - self.scroll;

        // Cards that left the list fade out at their last place.
        self.ghost = true;
        for (clip, b) in std::mem::take(&mut self.gone) {
            let k = self.mo.to(("gone", clip.path.as_os_str()), 1.0, 0.0, 55.0);
            if k > 0.0 {
                let q = r(b.x, zero + b.y, b.w, b.h);
                c.group(k, 0.0, 0.94 + 0.06 * k, q, || self.card(c, q, &clip));
                self.gone.push((clip, b));
            }
        }
        self.ghost = false;

        if clips.is_empty() {
            self.content = 0.0;
            if !self.clips.is_empty() && self.query.is_empty() && !self.fav_only {
                self.empty(c, p, icons::DEVICE_GAMEPAD_2, "No clips of this game", "");
            } else if self.fav_only && self.query.is_empty() {
                self.empty(c, p, icons::STAR, "No favorites", "");
            } else if self.query.is_empty() {
                let t = if self.state == 0 {
                    "Press Start to record".to_string()
                } else {
                    self.s.keys_text()
                };
                self.empty(c, p, icons::MOVIE, "No clips", &t);
            } else {
                self.empty(c, p, icons::SEARCH, "No clip found", "");
            }
            return;
        }

        let mut last = clips.len() - 1;
        // `y` counts from the top of the list. So scrolling does not mix with the glide of the cards.
        let mut land = None;
        let mut order = 0;
        for (i, clip) in clips.iter().enumerate() {
            let i = self.slot(&clip.path, i);
            last = last.max(i);
            let (col, row) = ((i % cols as usize) as f32, (i / cols as usize) as f32);
            let x = self.mo.px(("cx", clip.path.as_os_str()), p.x + pad + col * (cw + gap), 44.0);
            let cy = self.mo.px(("cy", clip.path.as_os_str()), 20.0 + row * (ch + gap), 44.0);
            let b = r(x, zero + cy, cw, ch);
            let seen = b.bottom() > p.y - 20.0 && b.y < p.bottom() + 20.0;
            // The cards come in one after the other.
            // Only when the view opens. While the user scrolls, they are there at once.
            let a = self.mo.enter(("card", clip.path.as_os_str()), if seen && coming { 5.0 * order as f32 } else { -1.0 }, 34.0);
            if seen {
                order += 1;
                if self.hidden(&clip.path) {
                    self.ask_thumb(&clip.path, false);
                } else {
                    c.group(a, 26.0 * (1.0 - a), 0.95 + 0.05 * a, b, || self.card(c, b, clip));
                }
                self.shown.push((clip.clone(), r(x, cy, cw, ch)));
                if self.land.as_ref().map_or(false, |l| l.0 == clip.path) {
                    land = Some(b);
                }
            } else if b.bottom() > p.y - p.h && b.y < p.bottom() + p.h {
                self.ask_thumb(&clip.path, true);
            }
        }
        let rows = (last + 1).div_ceil(cols as usize) as f32;
        self.content = 20.0 + rows * (ch + gap) + 6.0;
        // At the end of the whole list: how much space the clips need.
        if clips.len() == self.clips.len() {
            let y = self.mo.px("space", self.content - 10.0, 44.0);
            let t = if self.s.limit_gb > 0 { format!("{} of {} GB", self.space(), self.s.limit_gb) } else { self.space() };
            c.text(&t, r(p.x, zero + y, p.w, 20.0), 12.5, false, Al::C, SUB);
            self.content += 28.0;
        }
        // The clip from the viewer goes back to its card.
        if let Some((path, from)) = self.land.clone() {
            let k = self.mo.to(("land", self.turn), 0.0, 1.0, 40.0);
            match (land, self.imgs.get(&path)) {
                (Some(t), Some(img)) if k < 1.0 => {
                    // At the end it fades, so the text of the card does not jump in.
                    let a = ((1.0 - k) / 0.35).min(1.0);
                    c.group(a, 0.0, 1.0, t, || c.image(&path.display().to_string(), img, between(from, t, k), BIG));
                }
                _ => self.land = None,
            }
        }
        self.scroll_bar(c, p, self.content, self.scroll);
        self.pick_bar(c, p);
    }

    /// How many clips there are, and how much space they need.
    fn space(&self) -> String {
        if self.clips.is_empty() {
            return "No clips".into();
        }
        format!("{}, {}", clips_name(self.clips.len()), size_name(self.clips.iter().map(|c| c.bytes).sum()))
    }

    /// The first moment of a view.
    fn is_new(&self) -> bool {
        self.view_time.elapsed().as_secs_f32() < 0.25
    }

    /// What can be done with the selected clips. It comes in at the lower edge.
    unsafe fn pick_bar(&mut self, c: &Canvas, p: R) {
        let n = self.picked.len();
        let k = self.mo.on("pickbar", n > 0, 40.0);
        if k <= 0.0 {
            return;
        }
        let was = std::mem::replace(&mut self.ghost, n == 0);
        let t = format!("{} selected", n.max(1));
        let tw = c.g.text_width("88 selected", 13.0, true);
        let (aw, dw) = (c.g.text_width("Select all", 13.0, true) + 26.0, c.g.text_width("Delete", 13.0, true) + 48.0);
        let w = 18.0 + tw + 14.0 + aw + 8.0 + dw + 6.0 + 34.0 + 9.0;
        let b = r((p.x + (p.w - w) / 2.0).round(), p.bottom() - 70.0, w, 52.0);
        self.hit(b, Act::Nothing);
        c.group(k, 24.0 * (1.0 - k), 1.0, b, || {
            c.popup(b, 16.0, 0.6);
            c.text(&t, r(b.x + 18.0, b.y - 0.5, tw + 8.0, b.h), 13.0, true, Al::L, TEXT);
            let mut x = b.x + 18.0 + tw + 14.0;
            self.button(c, r(x, b.y + 10.0, aw, 32.0), None, "Select all", Act::PickAll, false);
            x += aw + 8.0;
            self.red_button(c, r(x, b.y + 10.0, dw, 32.0), Some(icons::TRASH), "Delete", Act::DeletePicked);
            x += dw + 6.0;
            self.icon_button(c, r(x, b.y + 9.0, 34.0, 34.0), icons::X, Act::PickNone);
        });
        self.ghost = was;
    }

    /// "Delete this clip?" in the middle of the window.
    unsafe fn draw_confirm(&mut self, c: &Canvas, all: R) {
        let open = self.confirm.is_some();
        if open {
            self.confirm_was = self.confirm.clone();
        }
        let Some(list) = self.confirm_was.clone() else { return };
        let k = self.mo.on("confirm", open, 32.0);
        if !open && k <= 0.0 {
            self.confirm_was = None;
            return;
        }
        let b = r(((all.w - 400.0) / 2.0).round(), ((all.h - 158.0) / 2.0 - 10.0).round(), 400.0, 158.0);
        (self.in_menu, self.ghost) = (true, !open);
        if open {
            self.hits.clear();
            self.hits.push((all, Act::No));
            self.hits.push((b, Act::Nothing));
        }
        c.fill(all, 0.0, C(0, 0.6 * k));
        c.group(k, 10.0 * (1.0 - k), 0.95 + 0.05 * k, b, || {
            c.popup(b, 24.0, 0.7);
            let (big, small) = match list.as_slice() {
                l if self.forever.is_some() => {
                    let n = l.len();
                    (if n == 1 { "Delete this clip for ever?".into() } else { format!("Delete {n} clips for ever?") }, (if n == 1 { "It does not fit in the recycle bin" } else { "They do not fit in the recycle bin" }).to_string())
                }
                l if self.limit_ask.is_some() => {
                    let gb = self.limit_ask.unwrap_or(0);
                    (if l.len() == 1 { "Delete the oldest clip?".into() } else { format!("Delete the {} oldest clips?", l.len()) }, format!("More than {gb} GB. They go to the recycle bin"))
                }
                [p] => ("Delete this clip?".to_string(), self.clips.iter().find(|x| x.path == *p).map_or(String::new(), title)),
                l => (format!("Delete {} clips?", l.len()), "They go to the recycle bin".to_string()),
            };
            c.text(&big, r(b.x + 22.0, b.y + 20.0, b.w - 44.0, 26.0), 16.0, true, Al::L, TEXT);
            c.text(&small, r(b.x + 22.0, b.y + 48.0, b.w - 44.0, 22.0), 13.0, false, Al::L, SUB);
            let w = (b.w - 44.0 - 10.0) / 2.0;
            self.button(c, r(b.x + 22.0, b.bottom() - 56.0, w, 34.0), None, "Cancel", Act::No, false);
            self.red_button(c, r(b.x + 32.0 + w, b.bottom() - 56.0, w, 34.0), Some(icons::TRASH), "Delete", Act::Yes);
        });
        (self.in_menu, self.ghost) = (false, false);
    }

    unsafe fn scroll_bar(&self, c: &Canvas, p: R, content: f32, at: f32) {
        let room = content - p.h;
        if room > 0.0 {
            let len = (p.h * p.h / content).max(36.0).min(p.h - 16.0);
            c.fill(r(p.right() - 9.0, p.y + 8.0 + (p.h - 16.0 - len) * (at / room).within(0.0, 1.0), 4.0, len), 2.0, wa(0.18));
        }
    }

    /// `ahead`: a clip that comes on the screen when the user scrolls a little more.
    fn ask_thumb(&mut self, p: &Path, ahead: bool) {
        if self.asked.insert(p.to_path_buf()) {
            (if ahead { &mut self.ahead } else { &mut self.want }).push(p.to_path_buf());
        }
    }

    /// The small picture of a clip. It fades in when it is ready.
    unsafe fn thumb(&mut self, c: &Canvas, clip: &Clip, t: R, rad: f32) {
        self.ask_thumb(&clip.path, false);
        c.fill(t, rad, WELL);
        let k = match self.img_at.get(&clip.path) {
            Some(i) if !self.mo.still => (i.elapsed().as_secs_f32() / 0.12).min(1.0),
            _ => 1.0,
        };
        self.mo.busy |= k < 1.0;
        match self.imgs.get(&clip.path) {
            Some(img) => c.group(k, 0.0, 1.0, t, || c.image(&clip.path.display().to_string(), img, t, rad)),
            None => c.icon(icons::MOVIE, t, 24.0, C(0x3a3a3a, 1.0)),
        }
        c.edge(t, rad, wa(0.16), wa(0.07));
    }

    /// The length of a clip, in the corner of its picture.
    unsafe fn badge(&self, c: &Canvas, clip: &Clip, t: R, d: f32) {
        if let Some(l) = clip.len {
            let s = clock(l);
            let w = c.g.text_width(&s, 11.0, true) + 12.0;
            let q = r(t.right() - w - d, t.bottom() - 19.0 - d, w, 19.0);
            c.fill(q, SMALL, C(0x000000, 0.72));
            c.text(&s, r(q.x, q.y - 0.5, q.w, q.h), 11.0, true, Al::C, WHITE);
        }
    }

    /// A clip in the library: its picture, with the name, the time and the length on it.
    unsafe fn card(&mut self, c: &Canvas, b: R, clip: &Clip) {
        let menu_here = self.menu.as_ref().map_or(false, |m| m.2 == Menu::Clip(clip.path.clone()));
        self.hit(b, Act::Open(clip.path.clone()));
        // The card stays in its state while the mouse button is down on it or on its menu button.
        let mine = self.down.as_ref().map_or(true, |d| matches!(&d.0, Act::Open(p) | Act::Menu(p) if *p == clip.path));
        let h = !self.ghost && self.menu.is_none() && mine && b.has(self.mouse.0, self.mouse.1);
        let up = h || menu_here;
        let k = self.mo.on(("up", clip.path.as_os_str()), up, 30.0);
        c.shadow(b, BIG, 5.0 + 5.0 * k, 0.5);
        self.thumb(c, clip, b, BIG);
        c.shade(b, BIG, b.bottom() - 92.0);
        // Only the edge gets brighter. The picture stays where it is.
        c.edge(b, BIG, wa(0.45 * k), wa(0.10 + 0.35 * k));
        // The mark for the selection.
        let m = self.mo.on("picking", !self.picked.is_empty(), 34.0);
        let o = self.mo.on(("picked", clip.path.as_os_str()), self.picked.contains(&clip.path), 30.0);
        if m > 0.0 {
            let q = r(b.x + 10.0, b.y + 10.0, 22.0, 22.0);
            c.group(m, 0.0, 0.7 + 0.3 * m, q, || {
                c.fill(q, 11.0, C(0, 0.55));
                c.ring(q.grow(-0.75), 10.25, wa(0.85), 1.5);
                c.group(o, 0.0, 0.5 + 0.5 * o, q, || {
                    c.fill(q, 11.0, WHITE);
                    c.icon(icons::CHECK, q, 14.0, INK);
                });
            });
            c.ring(b.grow(-1.0), BIG - 1.0, wa(0.95 * o), 2.0);
        }

        // A favorite has a white star. It is only a sign, not a button.
        let f = self.mo.on(("full", clip.path.as_os_str()), self.favs.contains(&clip.path), 36.0);
        if f > 0.0 {
            let q = r(b.right() - 32.0, b.y + 8.0, 24.0, 24.0);
            c.group(f, 0.0, 0.5 + 0.5 * f, q, || {
                c.fill(q, SMALL, C(0, 0.6));
                c.icon_full(icons::STAR, q, 13.0, WHITE);
            });
        }
        let y = b.bottom() - 45.0;
        let len = clip.len.map(clock).unwrap_or_default();
        let lw = c.g.text_width(&len, 12.5, true) + 4.0;
        c.text(&title(clip), r(b.x + 12.0, y, b.w - 24.0, 20.0), 13.5, true, Al::L, WHITE);
        let small = if self.s.sort == 3 { size_name(clip.bytes) } else { when(clip) };
        c.text(&small, r(b.x + 12.0, y + 18.0, b.w - 34.0 - lw.max(30.0), 18.0), 12.0, false, Al::L, C(0xd0d0d0, 1.0));
        // The length changes to the menu button.
        c.text(&len, r(b.right() - 12.0 - lw, y + 18.0, lw, 18.0), 12.5, true, Al::R, C(0xffffff, 1.0 - k));
        if k > 0.0 {
            let more = r(b.right() - 38.0, b.bottom() - 38.0, 30.0, 30.0);
            let a = Act::Menu(clip.path.clone());
            let was = self.ghost;
            self.ghost |= !up;
            // While the menu is open, its button stays lit.
            let l = if menu_here { self.mo.to(("lit", &a, false), 0.0, 1.0, 45.0) } else { self.lit(more, &a) };
            c.group(k, 0.0, 0.8 + 0.2 * k, more, || {
                c.fill(more, SMALL, C(0, 0.35));
                c.fill(more, SMALL, wa(0.18 * l.min(1.0) + 0.08 * (l - 1.0).max(0.0)));
                c.icon(icons::DOTS, more, 18.0, mix(C(0xe0e0e0, 1.0), WHITE, l));
            });
            self.ghost = was;
        }
    }

    /// The lines of a menu, and its width.
    fn lines(&self, m: &Menu) -> (f32, Vec<Line>) {
        let item = |t: &str, ic, a, on| Line::Item(t.to_string(), ic, a, on, String::new());
        let key = |t: &str, ic, a, k: &str| Line::Item(t.to_string(), ic, a, false, k.to_string());
        match m {
            Menu::Clip(p) => {
                let p = p.clone();
                let fav = if self.favs.contains(&p) { "Remove favorite" } else { "Favorite" };
                let mut v = vec![
                    key(fav, icons::STAR, Act::Fav(p.clone()), "F"),
                    key("Edit", icons::SCISSORS, Act::Edit(p.clone()), "E"),
                    key("Rename", icons::PENCIL, Act::Rename(p.clone()), "R"),
                    key("Copy", icons::COPY, Act::Copy(p.clone()), "C"),
                    key("Copy for Discord", icons::BRAND_DISCORD, Act::Discord(p.clone()), "P"),
                    key("Show in folder", icons::FOLDER, Act::Show(p.clone()), "O"),
                    key("Delete", icons::TRASH, Act::Delete(p.clone()), "D"),
                ];
                if self.view.page == Page::Library {
                    v.insert(3, key("Select", icons::CHECK, Act::Pick(p), "S"));
                }
                (208.0, v)
            }
            Menu::Devices(mic) => {
                let (want, list) = if *mic { (&self.s.mic_device, 1) } else { (&self.s.sound_device, 0) };
                let mut v = vec![item("Same as Windows", "", Act::Device(*mic, String::new()), want.is_empty())];
                // As many as fit in the smallest window.
                v.extend(self.devices.iter().flat_map(|d| &d[list]).take(16).map(|(id, name)| item(name, "", Act::Device(*mic, id.clone()), id == want)));
                (DEVICE_W, v)
            }
            Menu::Encoders => {
                let mut v = vec![item("Automatic", "", Act::Encoder(String::new()), self.s.encoder.is_empty())];
                v.extend(self.encoders.iter().flat_map(|l| &l[self.format()].0).take(8).map(|n| item(&encoder_name(n), "", Act::Encoder(n.clone()), *n == self.s.encoder)));
                (DEVICE_W, v)
            }
            Menu::Games => {
                let mut v = vec![Line::Head("Start the game, or choose its file")];
                v.extend(self.programs.iter().take(12).map(|(exe, name)| item(name, icons::DEVICE_GAMEPAD_2, Act::GameAdd(exe.clone(), name.clone()), false)));
                v.push(item("Choose a file", icons::FOLDER, Act::GameFile, false));
                (DEVICE_W, v)
            }
            Menu::Programs => {
                let mut v = vec![Line::Head("Start the program, or choose its file")];
                v.extend(self.programs.iter().take(12).map(|(exe, name)| item(name, icons::VOLUME, Act::ProgramAdd(exe.clone(), name.clone()), false)));
                v.push(item("Choose a file", icons::FOLDER, Act::ProgramFile, false));
                (DEVICE_W, v)
            }
            Menu::Save => (228.0, vec![key("Save as new clip", icons::FILE, Act::SaveCut(false), "N"), key("Overwrite this clip", icons::REFRESH, Act::SaveCut(true), "O")]),
            Menu::Parts => {
                let n = self.has.len();
                (PARTS_W, if n == 0 { vec![Line::Part(PARTS)] } else { (0..n).map(Line::Part).collect() })
            }
            Menu::Pill => {
                let on = self.state != 4;
                let film = self.film.is_some();
                (208.0, vec![key("Save clip", icons::MOVIE, Act::Save, "S"), key(if film { "Stop recording" } else { "Start recording" }, if film { icons::PLAYER_STOP } else { icons::PLAYER_RECORD }, Act::Record, "R"), key(if on { "Pause replay" } else { "Resume replay" }, if on { icons::PLAYER_PAUSE } else { icons::PLAYER_PLAY }, Act::Pause, "P")])
            }
            Menu::Sort => {
                let mut v = vec![Line::Head("Sort")];
                v.extend(SORTS.iter().map(|(n, t)| item(t, "", Act::Sort(*n), *n == self.s.sort)));
                let games = self.games();
                if !games.is_empty() {
                    v.push(Line::Head("Game"));
                    v.push(Line::Item("All games".into(), "", Act::Game(String::new()), self.game.is_empty(), self.clips.len().to_string()));
                    // As many as fit in the smallest window. The search finds the others.
                    v.extend(games.into_iter().take(10).map(|(k, n, count)| Line::Item(n, "", Act::Game(k.clone()), k == self.game, count.to_string())));
                }
                (248.0, v)
            }
        }
    }

    unsafe fn draw_menu(&mut self, c: &Canvas) {
        let open = self.menu.is_some();
        if open {
            self.menu_was = self.menu.clone();
        }
        let Some((mx, my, kind)) = self.menu_was.clone() else { return };
        let k = self.mo.on(("menu", mx.to_bits(), my.to_bits()), open, if open { 32.0 } else { 26.0 });
        if !open && k <= 0.0 {
            self.menu_was = None;
            return;
        }
        let (w, lines) = self.lines(&kind);
        let ih = 32.0;
        let tall = |l: &Line| match l {
            Line::Head(_) => 30.0,
            Line::Part(_) => 36.0,
            _ => ih,
        };
        let h = lines.iter().map(tall).sum::<f32>() + 12.0;
        // This menu lies over its button, so `my` is its lower edge.
        let my = if kind == Menu::Parts { my - h } else { my };
        let b = r(mx.min(self.w - w - 12.0).max(4.0), my.min(self.h - h - 12.0).max(4.0), w, h);
        self.in_menu = true;
        self.ghost = !open;
        if open {
            self.hits.clear();
            self.hits.push((r(0.0, 0.0, self.w, self.h), Act::CloseMenu));
            self.hits.push((b, Act::Nothing));
        }
        // It grows from its upper edge.
        let grow = 0.90 + 0.10 * k;
        c.group(k, -h * (1.0 - grow) / 2.0 - 6.0 * (1.0 - k), grow, b, || {
            c.popup(b, 18.0, 0.6);
            let mut y = b.y + 6.0;
            for (i, l) in lines.into_iter().enumerate() {
                let q = r(b.x + 6.0, y, w - 12.0, tall(&l));
                y += q.h;
                match l {
                    Line::Part(i) => self.part_line(c, q, i),
                    Line::Head(t) => {
                        if i > 0 {
                            c.fill(r(b.x + 1.0, q.y + 3.0, b.w - 2.0, 1.0), 0.0, wa(0.08));
                        }
                        c.text(t, r(q.x + 10.0, q.y + if i > 0 { 5.0 } else { 0.0 }, q.w - 20.0, 25.0), 12.0, false, Al::L, DIM);
                    }
                    Line::Item(t, ic, a, on, right) => {
                        let l = self.lit(q, &a);
                        // Delete is red, and its light is a lighter red.
                        let red = matches!(a, Act::Delete(_));
                        c.fill(q, SMALL, if red { C(0xff8f8a, 0.17 * l.min(1.3)) } else { wa(0.09 * l) });
                        let s = self.mo.on(("chosen", &a), on, 34.0);
                        let col = if red { mix(RED, C(0xff8f8a, 1.0), l) } else { WHITE };
                        let x = if ic.is_empty() { q.x + 10.0 } else { q.x + 10.0 + c.icon_text(ic, r(q.x + 10.0, q.y, 0.0, q.h), 13.0, false, col) + 10.0 };
                        // The number of clips, then the mark of the chosen line.
                        let end = q.right() - if ic.is_empty() { 34.0 } else { 8.0 };
                        let rw = if right.is_empty() { 0.0 } else { c.g.text_width(&right, 12.0, false) + 8.0 };
                        c.text(&t, r(x, q.y - 0.5, end - rw - x, q.h), 13.0, false, Al::L, col);
                        c.text(&right, r(end - rw, q.y - 0.5, rw, q.h), 12.0, false, Al::R, SUB);
                        if s > 0.0 {
                            let m = r(q.right() - 26.0, q.y, 16.0, q.h);
                            c.group(s, 0.0, 0.6 + 0.4 * s, m, || {
                                c.icon_text(icons::CHECK, m, 13.0, false, WHITE);
                            });
                        }
                    }
                }
            }
        });
        self.in_menu = false;
        self.ghost = false;
    }

    /// "Copy for Discord". The icon fills while the file is made, then a check mark takes its place for a moment.
    unsafe fn discord_icon(&mut self, c: &Canvas, b: R, path: &Path) {
        let part = self.sharing.as_ref().filter(|s| s.0 == *path).map(|s| s.1);
        let ready = self.shared.as_ref().map_or(false, |s| s.0 == *path && s.1.elapsed().as_millis() < 1800);
        let work = self.mo.on("sharing", part.is_some(), 34.0);
        let done = self.mo.on("shared", ready, 34.0);
        // Somebody must take the check mark away.
        self.mo.busy |= ready;
        // The last value stays while the icon changes back.
        let fill = self.mo.px("sharepart", part.map_or(if work > 0.0 { 100.0 } else { 0.0 }, |p| p * 100.0), if part == Some(0.0) || work == 0.0 { 0.0 } else { 90.0 }) / 100.0;
        if part.is_some() || ready {
            self.hits.push((b, Act::Nothing));
        }
        if work < 1.0 && done < 1.0 {
            let k = (1.0 - work) * (1.0 - done);
            let was = self.ghost;
            self.ghost |= part.is_some() || ready;
            c.group(k, 0.0, 1.0, b, || self.icon_button(c, b, icons::BRAND_DISCORD, Act::Discord(path.to_path_buf())));
            self.ghost = was;
        }
        if work > 0.0 {
            c.group(work * (1.0 - done), 0.0, 1.0, b, || {
                c.icon(icons::BRAND_DISCORD, b, 18.0, wa(0.25));
                // The icon itself is 18 px high and fills from below.
                let h = 18.0 * fill;
                c.clip(r(b.x, b.y + 26.0 - h, b.w, h), 0.0);
                c.icon(icons::BRAND_DISCORD, b, 18.0, WHITE);
                c.unclip();
            });
        }
        if done > 0.0 {
            c.group(done, 0.0, 0.6 + 0.4 * done, b, || c.icon(icons::CHECK, b, 18.0, WHITE));
        }
    }

    /// One sound in the menu: a click on the icon turns it off, the slider sets the loudness.
    unsafe fn part_line(&mut self, c: &Canvas, q: R, i: usize) {
        let (level, on, most) = if i < PARTS { (self.parts[i].0, self.parts[i].1, 1.0) } else { (self.gain, self.gain > 0.0, 2.0) };
        let name = self.has.get(i).map_or("Sound", |n| n).to_string();
        let (icon, off) = match &name[..] {
            "Game" => (icons::DEVICE_GAMEPAD_2, icons::DEVICE_GAMEPAD_2),
            "Voice chat" => (icons::HEADSET, icons::HEADSET_OFF),
            "Microphone" => (icons::MICROPHONE, icons::MICROPHONE_OFF),
            "Other sounds" => (icons::MUSIC, icons::MUSIC),
            _ => (icons::VOLUME, icons::VOLUME_OFF),
        };
        let k = self.mo.on(("part", i), on, 34.0);
        let b = r(q.x + 1.0, q.y + 1.0, 34.0, 34.0);
        let l = self.lit(b, &Act::PartOff(i));
        self.glow(c, b, SMALL, l);
        let col = mix(mix(DIM, SUB, l.min(1.0)), WHITE, k);
        // The sign with the line fades over the other one.
        c.group(k, 0.0, 1.0, b, || c.icon(icon, b, 18.0, col));
        c.group(1.0 - k, 0.0, 1.0, b, || c.icon(off, b, 18.0, col));
        c.text(&name, r(q.x + 43.0, q.y - 0.5, 104.0, q.h), 13.0, false, Al::L, mix(DIM, WHITE, k));
        let t = r(q.x + 154.0, q.y + q.h / 2.0 - 2.0, q.w - 154.0 - 66.0, 4.0);
        let ms = if self.is_down(&Act::PartLevel(i)) { 0.0 } else { 60.0 };
        c.group(0.4 + 0.6 * k, 0.0, 1.0, q, || self.slider(c, t, level / most, 9.0, Act::PartLevel(i), ms));
        let s = if on { format!("{:.0} %", F(level as f64 * 100.0)) } else { "Off".to_string() };
        c.text(&s, r(q.right() - 58.0, q.y - 0.5, 50.0, q.h), 13.0, false, Al::R, mix(DIM, WHITE, k));
    }

    unsafe fn set_part(&mut self, i: usize, level: f32) {
        if i < PARTS {
            // 0 is the same as off. The slider starts at 100 % when the sound comes back.
            self.parts[i] = ((level.within(0.0, 1.0) * 100.0).round() / 100.0, level > 0.005);
        } else {
            self.set_gain(level * 2.0);
        }
        self.tell_parts();
    }

    /// The player gets the levels of the separate sounds.
    unsafe fn tell_parts(&mut self) {
        let parts = self.sound().parts;
        if let Some(p) = &self.player {
            if parts != Sound::SAME.parts {
                p.load_parts(self.has.len());
            }
            p.levels(parts);
        }
    }

    /// The message that is on the screen belongs to the last delete.
    fn can_undo(&self) -> bool {
        self.undo.is_some() && self.note.as_ref().map_or(false, |n| n.0.contains(" deleted"))
    }

    unsafe fn draw_note(&mut self, c: &Canvas, p: R) {
        let open = self.note.is_some();
        if open {
            self.note_was = self.note.clone();
            self.undo_was = self.can_undo();
        }
        let Some((t, _, bad)) = self.note_was.clone() else { return };
        let k = self.mo.on("note", open, 45.0);
        if !open && k <= 0.0 {
            self.note_was = None;
            return;
        }
        // After a delete the message has a button.
        let undo = self.undo_was;
        let bw = if undo { c.g.text_width("Undo", 13.0, true) + 46.0 } else { 0.0 };
        let w = self.mo.px("notew", c.g.text_width(&t, 13.0, true) + 54.0 + bw, 36.0);
        // Over the picture, not over the controls.
        let up = match self.view.page {
            Page::Viewer => 126.0,
            Page::Editor => 192.0,
            _ => 56.0,
        };
        let b = r(p.x + (p.w - w) / 2.0, p.bottom() - up, w, 38.0);
        c.group(k, 16.0 * (1.0 - k), 0.96 + 0.04 * k, b, || {
            c.popup(b, 16.0, 0.7);
            if bad {
                c.fill(b, BIG, C(RED.0, 0.10));
                c.ring(b.grow(-0.5), BIG - 0.5, C(RED.0, 0.65), 1.0);
            }
            let col = if bad { RED } else { TEXT };
            c.icon_text(if bad { icons::ALERT_TRIANGLE } else { icons::CHECK }, r(b.x + 14.0, b.y, 28.0, 38.0), 13.0, true, col);
            c.text(&t, r(b.x + 39.0, b.y - 0.5, w - 44.0 - bw, 38.0), 13.0, true, Al::L, col);
            if undo {
                let q = r(b.right() - bw - 1.0, b.y + 5.0, bw - 4.0, 28.0);
                let was = std::mem::replace(&mut self.ghost, !open);
                let l = self.lit(q, &Act::Undo);
                self.ghost = was;
                c.fill(q, SMALL, mix(wa(0.10), wa(0.20), l));
                c.icon_text(icons::ARROW_BACK_UP, r(q.x + 7.0, q.y, 24.0, 28.0), 13.0, true, WHITE);
                c.text("Undo", r(q.x + 32.0, q.y - 0.5, q.w - 34.0, 28.0), 13.0, true, Al::L, WHITE);
            }
        });
    }

    // The place of the timeline depends only on the size of the panel.
    fn length(&self) -> f64 {
        let l = self.player.as_ref().map_or(0.0, |p| unsafe { p.len() });
        if l > 0.0 {
            return l;
        }
        self.view.clip.as_ref().and_then(|p| self.clips.iter().find(|c| c.path == *p)).and_then(|c| c.len).unwrap_or(0.0)
    }

    fn is_cut(&self) -> bool {
        let l = self.length();
        let (a, b) = self.ends();
        l > 0.0 && b > 0.0 && (a > 0.05 || b < l - 0.05 || self.kept().len() > 1)
    }

    /// The start of the first part and the end of the last one. (0, 0) before the clip is open.
    fn ends(&self) -> (f64, f64) {
        (self.pieces.first().map_or(0.0, |p| p.a), self.pieces.last().map_or(0.0, |p| p.b))
    }

    fn piece(&mut self, a: f64, b: f64) -> Part {
        self.piece_nr += 1;
        Part { id: self.piece_nr, a, b }
    }

    #[cfg(test)]
    fn set_pieces(&mut self, list: &[(f64, f64)]) {
        self.pieces = list.iter().map(|p| self.piece(p.0, p.1)).collect();
    }

    /// What the new clip has: from, to. A split alone changes nothing.
    fn kept(&self) -> Vec<(f64, f64)> {
        let mut v: Vec<(f64, f64)> = vec![];
        for p in &self.pieces {
            match v.last_mut() {
                Some(l) if p.a - l.1 < 0.001 => l.1 = p.b,
                _ => v.push((p.a, p.b)),
            }
        }
        v
    }

    /// The same for the worker: up to the first and the last picture.
    fn parts_to_save(&self) -> Vec<(f64, f64)> {
        let mut v = self.kept();
        if !self.is_cut() || v.is_empty() {
            return vec![(0.0, 1e9)];
        }
        if v[0].0 < 0.05 {
            v[0].0 = 0.0;
        }
        if let Some(l) = v.last_mut().filter(|l| l.1 >= self.length() - 0.05) {
            l.1 = 1e9;
        }
        v
    }

    /// The part at the playhead.
    fn piece_here(&self) -> Option<usize> {
        let pos = self.position().0;
        self.pieces.iter().rposition(|p| pos >= p.a - 0.001 && pos < p.b + 0.001)
    }

    /// The playhead is at a place that is not in the new clip: from, to, and the place of a part there in `pieces`.
    fn gap_here(&self) -> Option<(f64, f64, usize)> {
        let pos = self.position().0;
        if self.pieces.is_empty() || self.piece_here().is_some() {
            return None;
        }
        let i = self.pieces.iter().take_while(|p| p.b <= pos).count();
        let a = if i > 0 { self.pieces[i - 1].b } else { 0.0 };
        let b = self.pieces.get(i).map_or(self.length(), |p| p.a);
        (b - a >= 0.05).then_some((a, b, i))
    }

    /// Go to the next picture, or the one before.
    unsafe fn next_picture(&mut self, on: bool) {
        let one = if self.one > 0.0 { self.one } else { 1.0 / 60.0 };
        if let Some(p) = &self.player {
            p.play(false);
            // A little after the start of the picture, so that no rounding gives the one before.
            let now = (p.pos() / one + 0.01).floor();
            p.seek(((now + if on { 1.0 } else { -1.0 }).max(0.0) + 0.15) * one);
            self.jumped = Instant::now();
            self.animate();
        }
    }

    fn can_split(&self) -> bool {
        let pos = self.position().0;
        !self.saving && self.down.is_none() && self.piece_here().map_or(false, |i| pos >= self.pieces[i].a + LEAST && pos <= self.pieces[i].b - LEAST)
    }

    fn remember(&mut self) {
        if self.steps.last() != Some(&self.pieces) {
            self.steps.push(self.pieces.clone());
        }
    }

    /// Which end of which part this is.
    fn end_of(&self, a: &Act) -> Option<(usize, bool)> {
        match a {
            Act::TrimA => Some((0, false)),
            Act::TrimB => Some((self.pieces.len().max(1) - 1, true)),
            Act::End(i, end) => Some((*i, *end)),
            _ => None,
        }
        .filter(|e| e.0 < self.pieces.len())
    }

    /// Make the timeline larger (`by` < 1) or smaller around this place on the screen.
    fn zoom(&mut self, x: f32, by: f64) {
        let (t, (lo, hi), len) = (self.wave_box, self.look, self.length());
        if len <= 0.0 || t.w <= 0.0 {
            return;
        }
        let f = ((x - t.x) / t.w).within(0.0, 1.0) as f64;
        let w = ((hi - lo) * by).within((1.5 / len).min(1.0), 1.0);
        self.pan(lo + f * (hi - lo) - f * w, w);
    }

    fn pan(&mut self, lo: f64, w: f64) {
        let lo = lo.min(1.0 - w).max(0.0);
        self.look = if w > 0.999 { (0.0, 1.0) } else { (lo, lo + w) };
    }

    /// The time at this place of the timeline.
    fn time_at(&self, t: R, x: f32) -> f64 {
        let (lo, hi) = if self.view.page == Page::Editor { self.seen } else { (0.0, 1.0) };
        (lo + ((x - t.x) / t.w).within(0.0, 1.0) as f64 * (hi - lo)).within(0.0, 1.0) * self.length()
    }

    /// The player is in a part that goes away: the start of the next one.
    fn after_hole(&self, pos: f64) -> Option<f64> {
        self.kept().windows(2).find(|w| pos >= w[0].1 - 0.01 && pos < w[1].0 - 0.03).map(|w| w[1].0)
    }

    /// The changes to the sound of the open clip.
    fn sound(&self) -> Sound {
        let level = std::array::from_fn(|i| if i >= self.has.len() { 1.0 } else if self.parts[i].1 { self.parts[i].0 } else { 0.0 });
        Sound { gain: self.gain, parts: level, only_mix: false, ..Sound::SAME }
    }

    /// There is something to save: another start or end, or another loudness.
    fn is_changed(&self) -> bool {
        self.is_cut() || (self.sound() != Sound::SAME && self.length() > 0.0)
    }

    /// The picture of the open clip, as large as possible in `area`. Returns its place.
    /// The last picture stays until the clip has its own one. So there is never a black moment.
    unsafe fn video(&mut self, c: &Canvas, area: R, rad: f32) -> R {
        let mut now = self.player.as_ref().and_then(|p| p.frame.as_ref());
        // The first picture of a clip goes to the graphics card in small steps. Until then the last picture stays, if there is one.
        if let (Some(i), true) = (now, self.loaded_nr != self.open_nr && !self.hwnd.is_invalid()) {
            if c.load("video", i, Some(3.0)) {
                self.loaded_nr = self.open_nr;
            } else {
                now = None;
                self.mo.busy = true;
            }
        }
        let old = fit(area, self.last_pic.as_ref().or(now));
        let v = fit(area, now.or(self.last_pic.as_ref()));
        let k = if self.last_pic.is_none() { 1.0 } else { self.mo.on(("pic", self.open_nr), now.is_some(), 28.0) };
        // From the card or the other view, the picture glides to its place here.
        let (mut at, mut old) = (v, old);
        if let Some(from) = self.fly {
            let f = self.mo.to(("fly", self.turn), 0.0, 1.0, 38.0);
            (at, old) = (between(from, at, f), between(from, old, f));
            if f >= 1.0 {
                self.fly = None;
            }
        }
        // To full screen and back, the picture glides from the place on the screen where it was.
        if let Some((from, t)) = self.grow {
            let g = 1.0 - (1.0 - (t.elapsed().as_secs_f32() / 0.24).min(1.0)).powi(4);
            if g >= 1.0 || self.mo.still {
                self.grow = None;
            } else {
                self.mo.busy = true;
                let b = between(from, v, g);
                if self.full.is_none() {
                    // The window is small again, but the picture is still larger than its place.
                    self.on_top = Some((b, rad * g));
                    self.video_at = v;
                    c.fill(v, rad, C(0, 1.0));
                    return v;
                }
                (at, old) = (b, b);
            }
        }
        if rad > 0.0 {
            c.shadow(at, rad, 12.0, 0.6);
            c.fill(at, rad, C(0, 1.0));
        }
        if let (Some(i), true) = (&self.last_pic, k < 1.0) {
            c.image("last", i, old, rad);
        }
        if let Some(i) = now {
            c.group(k, 0.0, 1.0, at, || c.image("video", i, at, rad));
        }
        if rad > 0.0 {
            c.edge(at, rad, wa(0.18), wa(0.08));
        }
        if k >= 1.0 && now.is_some() {
            self.last_pic = None;
        }
        self.video_at = v;
        v
    }

    /// The place in the clip that the markers show. After a jump they glide for a moment.
    fn position(&self) -> (f64, f32) {
        let pos = self.drag_pos.unwrap_or_else(|| self.player.as_ref().map_or(0.0, |p| unsafe { p.pos() }));
        (pos, if self.jumped.elapsed().as_millis() < 300 { 28.0 } else { 0.0 })
    }

    fn playing(&self) -> bool {
        self.player.as_ref().map_or(false, |p| unsafe { p.playing() })
    }

    /// A clip over the whole panel, without a gap. The controls lie on it and hide while the mouse rests.
    unsafe fn viewer(&mut self, c: &Canvas, p: R) {
        let Some(path) = self.view.clip.clone() else { return };
        let full = self.full.is_some();
        if !full {
            // What the clip does not cover shows the clip itself, large and dark.
            c.fill(p, 0.0, C(0, 1.0));
            if let Some(i) = self.imgs.get(&path) {
                c.image(&path.display().to_string(), i, p, 0.0);
                c.fill(p, 0.0, C(0, 0.74));
            }
        }
        self.video(c, p, 0.0);
        self.hits.push((p, Act::Play));
        let playing = self.playing();
        let hide = playing && self.moved.elapsed().as_secs_f32() > 2.0 && self.down.is_none() && self.menu.is_none() && self.focus.is_none();
        let k = self.mo.on("controls", !hide, 36.0);
        if k > 0.0 {
            let w = (p.w - 40.0).min(980.0);
            let b = r((p.x + (p.w - w) / 2.0).round(), p.bottom() - 72.0, w, 52.0);
            self.ghost = hide;
            if !hide {
                self.hits.push((b, Act::Nothing));
            }
            self.on_video = true;
            c.group(k, 14.0 * (1.0 - k), 1.0, b, || {
                // Frosted glass: the clip behind it, very soft, with a dark tint and light on the upper edge.
                let v = self.video_at;
                if let Some(i) = self.player.as_ref().and_then(|p| p.frame.as_ref()).or(self.last_pic.as_ref()).or(self.imgs.get(&path)) {
                    c.frost(i, v, b, BIG);
                }
                c.fill(b, BIG, C(0x101010, 0.5));
                c.fill_v(b, BIG, wa(0.07), wa(0.015));
                c.edge(b, BIG, wa(0.3), wa(0.1));
                self.controls(c, b, path, playing);
            });
            (self.ghost, self.on_video) = (false, false);
        }
    }

    unsafe fn controls(&mut self, c: &Canvas, b: R, path: PathBuf, playing: bool) {
        let full = self.full.is_some();
        let y = b.y + 9.0;
        let one = |x: f32| r(x, y, 34.0, 34.0);
        self.plain(c, one(b.x + 6.0), (icons::PLAYER_SKIP_BACK_FILLED, icons::PLAYER_SKIP_BACK_FILLED), false, 17.0, Act::Prev);
        self.plain(c, one(b.x + 42.0), (icons::PLAYER_PLAY_FILLED, icons::PLAYER_PAUSE_FILLED), playing, 24.0, Act::Play);
        self.plain(c, one(b.x + 78.0), (icons::PLAYER_SKIP_FORWARD_FILLED, icons::PLAYER_SKIP_FORWARD_FILLED), false, 17.0, Act::Next);

        // From the right: full screen, favorite, volume. The other things are in the menu of the right mouse button.
        let mut x = b.right() - 42.0;
        self.icon_button(c, one(x), if full { icons::MINIMIZE } else { icons::MAXIMIZE }, Act::Full);
        x -= 36.0;
        let fav = self.favs.contains(&path);
        self.star(c, one(x), fav, Act::Fav(path));
        x -= 90.0;
        let part = self.s.volume as f32 / 100.0;
        let ms = if self.is_down(&Act::Volume) { 0.0 } else { 60.0 };
        self.slider(c, r(x, y + 15.0, 66.0, 4.0), part, 9.0, Act::Volume, ms);
        x -= 8.0;
        x -= 36.0;
        let q = one(x);
        let k = self.lit(q, &Act::Mute);
        let m = self.mo.on("muted", self.s.volume == 0, 55.0);
        self.glow(c, q, SMALL, k);
        let col = mix(C(0xd8d8d8, 1.0), WHITE, k);
        c.icon(icons::VOLUME, q, 18.0, C(col.0, 1.0 - m));
        c.icon(icons::VOLUME_OFF, q, 18.0, C(col.0, m));

        let len = self.length().max(0.001);
        let (pos, ms) = self.position();
        let (a, z) = (clock(pos.min(len).floor()), clock(self.length()));
        let tw = c.g.text_width(&z, 12.5, true) + 4.0;
        c.text(&a, r(b.x + 120.0, y - 0.5, tw, 34.0), 12.5, true, Al::R, TEXT);
        c.text(&z, r(x - 10.0 - tw, y - 0.5, tw, 34.0), 12.5, false, Al::L, C(0xd8d8d8, 1.0));
        let t = r(b.x + 120.0 + tw + 14.0, y + 15.0, x - 10.0 - 2.0 * tw - 28.0 - b.x - 120.0, 4.0);
        self.slider(c, t, (pos / len) as f32, 0.0, Act::Seek, ms);
    }

    /// All clips in a column on the left of the editor. A click opens the clip there.
    unsafe fn picker(&mut self, c: &Canvas, p: R, w: f32) {
        let clips = self.sorted(self.clips.clone());
        let th = ((w - 4.0) * 9.0 / 16.0).round();
        let step = th + 32.0;
        let now = clips.iter().position(|x| Some(&x.path) == self.view.clip.as_ref());
        self.pick_len = clips.len() as f32 * step + 14.0;
        if std::mem::take(&mut self.pick_find) {
            self.pick_to = now.unwrap_or(0) as f32 * step - (p.h - step) / 2.0;
        }
        self.pick_to = self.pick_to.within(0.0, (self.pick_len - p.h).max(0.0));
        let s = (self.mo.px("pick", self.pick_to, 38.0) * self.scale).round() / self.scale;
        let zero = p.y + 14.0 - s;
        self.pick_at.clear();
        for (i, clip) in clips.iter().enumerate() {
            let slot = self.slot(&clip.path, i);
            let y = zero + self.mo.px(("py", clip.path.as_os_str()), slot as f32 * step, 44.0);
            if y > p.bottom() || y + step < p.y {
                // The next ones above and below are ready before they are visible.
                if y < p.bottom() + 1.5 * p.h && y + step > p.y - 1.5 * p.h {
                    self.ask_thumb(&clip.path, true);
                }
                continue;
            }
            let a = self.mo.enter(("pick", clip.path.as_os_str()), if self.is_new() { 6.0 * ((y - p.y) / step).max(0.0) } else { -1.0 }, 32.0);
            let t = r(p.x + 2.0 - 24.0 * (1.0 - a), y, w - 4.0, th);
            let on = now == Some(i);
            let k = self.lit(r(t.x, t.y, t.w, th + 22.0), &Act::Edit(clip.path.clone())).min(1.0);
            let o = self.mo.on(("pon", clip.path.as_os_str()), on, 36.0);
            self.pick_at.push((clip.path.clone(), t));
            if self.hidden(&clip.path) {
                self.ask_thumb(&clip.path, false);
                continue;
            }
            self.thumb(c, clip, t, SMALL);
            // The open clip and the one under the mouse are bright.
            c.fill(t.grow(0.5), SMALL + 0.5, C(PANEL.0, (0.45 * (1.0 - k.max(o))).max(1.0 - a)));
            self.badge(c, clip, t, 4.0);
            c.text(&title(clip), r(t.x + 2.0, t.bottom() + 1.0, t.w - 4.0, 20.0), 11.5, true, Al::L, C(mix(SUB, WHITE, k.max(o)).0, a));
        }
        if let Some(i) = now {
            let i = self.slot(&clips[i].path, i);
            let y = zero + self.mo.px("pmark", i as f32 * step, 38.0);
            c.ring(r(p.x + 1.0, y - 1.0, w - 2.0, th + 2.0), SMALL + 1.0, WHITE, 2.0);
        }
        c.fill(r(p.x + w + 11.0, p.y, 1.0, p.h), 0.0, wa(0.08));
    }

    unsafe fn editor(&mut self, c: &Canvas, p: R) {
        let Some(path) = self.view.clip.clone() else {
            self.empty(c, p, icons::SCISSORS, "No clips", "");
            return;
        };
        // The column with the clips goes in and out on the left.
        let side = 152.0;
        let shown = self.mo.on("column", self.s.column, 42.0);
        if shown > 0.0 {
            let was = std::mem::replace(&mut self.ghost, !self.s.column);
            self.picker(c, r(p.x + 12.0 - (side + 24.0) * (1.0 - shown), p.y, side, p.h), side);
            self.ghost = was;
        }
        let room = ((side + 24.0) * shown).round();
        let p = r(p.x + room, p.y, p.w - room, p.h);

        let pad = 16.0;
        let foot = 124.0;
        let v = self.video(c, r(p.x + pad, p.y + pad, p.w - 2.0 * pad, p.h - foot - pad), BIG);
        let playing = self.playing();
        let h = self.hit(v, Act::Play) && !playing;
        let k = self.mo.on("videosign", h, 36.0);
        self.play_sign(c, v, BIG, 52.0, k);

        // Timeline: pictures of the clip, white frame around the part that stays.
        let len = self.length().max(0.001);
        let t = r(p.x + pad + 14.0, p.bottom() - foot + 14.0, p.w - 2.0 * pad - 28.0, 46.0);
        self.wave_box = t;
        c.sunk(r(t.x - 14.0, t.y - 3.0, t.w + 28.0, t.h + 6.0), SMALL);
        self.hits.push((t, Act::Seek));
        // Also a little above it: there is the head of the playhead.
        self.hits.insert(self.hits.len() - 1, (r(t.x, t.y - 11.0, t.w, 11.0), Act::Seek));
        // The part of the clip that is visible. The playhead stays in it.
        let (lo, hi) = self.look;
        let f = self.position().0 / len;
        if hi - lo < 1.0 && self.down.is_none() && (playing || self.jumped.elapsed().as_millis() < 300) && (f < lo || f > hi) {
            self.pan(f - 0.1 * (hi - lo), hi - lo);
        }
        // At the border, the timeline goes on under the mouse.
        if hi - lo < 1.0 && self.down.as_ref().map_or(false, |d| d.0 == Act::Seek || self.end_of(&d.0).is_some()) {
            let x = self.mouse.0;
            let way = if x < t.x + 6.0 { -1.0 } else if x > t.right() - 6.0 { 1.0 } else { 0.0 };
            if way != 0.0 && (way < 0.0 && lo > 0.0 || way > 0.0 && hi < 1.0) {
                self.pan(lo + way * (hi - lo) * 0.8 * self.mo.step() as f64, hi - lo);
                self.drag();
                self.mo.busy = true;
            }
        }
        let ms = if self.is_down(&Act::Pan) { 0.0 } else { 30.0 };
        let lo = self.mo.px("looka", (self.look.0 * 1e6) as f32, ms) as f64 / 1e6;
        let hi = self.mo.px("lookb", (self.look.1 * 1e6) as f32, ms) as f64 / 1e6;
        self.seen = (lo, hi.max(lo + 1e-4));
        let zoom = (1.0 / (self.seen.1 - lo)) as f32;
        let fx = |f: f32| t.x + t.w * ((f as f64 - lo) as f32 * zoom);
        let zoomed = zoom > 1.001;
        if zoomed {
            c.clip(t, 0.0);
        }
        // Each new picture fades over the one of the clip before. Zoomed in, each one is there several times.
        let more = zoom.round().max(1.0) as usize;
        let n = (STRIP * more) as f32;
        for j in 0..STRIP * more {
            let (x, end) = (fx(j as f32 / n), fx((j + 1) as f32 / n) + 0.5);
            if end < t.x || x > t.right() {
                continue;
            }
            let i = j / more;
            // Before the clip is open there are no pictures.
            let Some((old, new, at)) = self.strip.get(i) else { break };
            let q = r(x, t.y, if zoomed { end - x } else { (end - x).min(t.right() - x) }, t.h);
            let k = if self.mo.still { 1.0 } else { (at.elapsed().as_secs_f32() / 0.15).min(1.0) };
            if let (Some(im), true) = (old, k < 1.0 || new.is_none()) {
                c.image(&format!("strip{i}o"), im, q, 0.0);
            }
            if let Some(im) = new {
                self.mo.busy |= k < 1.0;
                c.group(k, 0.0, 1.0, q, || c.image(&format!("strip{i}"), im, q, 0.0));
            }
        }
        // After a cut: only the rest is there, and it grows.
        if let Some(s) = &mut self.snip {
            s.t += self.mo.step();
            if s.alpha() <= 0.0 || self.mo.still {
                self.snip = None;
            }
        }
        if let Some(s) = &self.snip {
            self.mo.busy = true;
            let k = s.alpha();
            c.fill(t, 0.0, C(WELL.0, k));
            c.group(k, 0.0, 1.0, t, || {
                for x in &s.rest {
                    let (a, b) = s.place(x);
                    c.pixels(&x.px, x.w, s.h, r(t.x + t.w * a, t.y, t.w * (b - a), t.h));
                }
            });
        }
        // How loud the clip is: a light line over the pictures. The user can pull it up and down.
        let calm = 1.0 - self.snip.as_ref().map_or(0.0, |s| s.alpha());
        let k = self.mo.to(("wave", self.wave_nr), 0.0, 1.0, 50.0);
        let count = self.wave.len().max(self.wave_was.len());
        let on_line = !self.ghost && self.menu.is_none() && (self.is_down(&Act::Gain) || (self.down.is_none() && self.at(self.mouse.0, self.mouse.1).map_or(false, |h| h.1 == Act::Gain)));
        let l = self.mo.on("gain", on_line, 28.0);
        if count > 1 {
            let at = |v: &[f32], i: usize| v.get(i).copied().unwrap_or(0.0);
            let g = self.mo.px("gainv", self.gain * 100.0, if self.is_down(&Act::Gain) { 0.0 } else { 34.0 }) / 100.0;
            let pts: Vec<(f32, f32)> = (0..count)
                .map(|i| (fx(i as f32 / (count - 1) as f32), wave_place(t, g, at(&self.wave_was, i) * (1.0 - k) + at(&self.wave, i) * k)))
                .collect();
            c.fill(t, 0.0, C(0, 0.28 * calm));
            c.line(&pts, C(0, 0.4 * calm), 3.0 + l);
            c.line(&pts, wa((0.7 + 0.3 * l) * calm), 1.3 + 0.7 * l);
        }
        if zoomed {
            c.unclip();
        }
        if self.dust.as_ref().map_or(false, |a| a.clips.is_empty()) {
            self.draw_dust(c);
        }
        if zoomed {
            // The ends of the clip can be just outside.
            c.clip(r(t.x - 14.0, t.y - 12.0, t.w + 28.0, t.h + 18.0), 0.0);
        }
        let list = if self.snip.is_some() || self.pieces.is_empty() { vec![Part { id: 0, a: 0.0, b: len }] } else { self.pieces.clone() };
        let ends = self.snip.as_ref().map(|s| s.ends());
        // An end follows the mouse at once, and glides at all other times.
        let ms = if self.down.is_some() || ends.is_some() { 0.0 } else { 34.0 };
        let at: Vec<(f32, f32)> = list
            .iter()
            .map(|p| {
                let (a, b) = ends.unwrap_or(((p.a / len) as f32, (p.b / len) as f32));
                let mut go = |end: bool, f: f32| fx(self.mo.px(("end", p.id, end), f * 1e6, ms) / 1e6);
                (go(false, a), go(true, b))
            })
            .collect();
        // What goes away is dark. When it turns to dust, it gets its light back.
        let full = 0.78 * self.snip.as_ref().map_or(1.0, |s| (1.0 - s.t / 0.12).max(0.0));
        let dark = |a: f32, b: f32, k: f32| {
            let (a, b) = (a.max(t.x), b.min(t.right()));
            if b > a && k > 0.0 {
                c.fill(r(a, t.y, b - a, t.h), 0.0, C(WELL.0, full * k));
            }
        };
        let fade = self.fade.map(|(a, b, gone, since)| (fx((a / len) as f32), fx((b / len) as f32), gone, if self.mo.still { 1.0 } else { (since.elapsed().as_secs_f32() / 0.16).min(1.0) })).filter(|f| f.3 < 1.0);
        self.mo.busy |= fade.is_some();
        if fade.is_none() {
            self.fade = None;
        }
        let mut x = fx(0.0);
        for (a, b) in at.iter().copied().chain([(fx(1.0), 0.0)]) {
            match fade {
                Some((from, to, true, k)) => {
                    let (from, to) = (from.within(x, a.max(x)), to.within(x, a.max(x)));
                    dark(x, from, 1.0);
                    dark(from, to, k);
                    dark(to, a, 1.0);
                }
                _ => dark(x, a, 1.0),
            }
            x = b;
        }
        if let Some((from, to, false, k)) = fade {
            dark(from, to, 1.0 - k);
        }
        // Each part has a frame and two ends to pull. The one at the playhead is white.
        let (count, here) = (list.len(), if self.snip.is_some() { Some(0) } else { self.piece_here() });
        for (i, p) in list.iter().enumerate() {
            let (xa, xb) = at[i];
            let me = self.mo.to(("here", p.id), 0.0, (count == 1 || here == Some(i)) as u32 as f32, 30.0);
            let wide = xb - xa;
            // The room on each side. An end lies outside of its part when there is room, else on it.
            let (left, right) = (if i > 0 { xa - at[i - 1].1 } else { f32::MAX }, if i + 1 < count { at[i + 1].0 - xb } else { f32::MAX });
            let own = |room: f32| if room == f32::MAX { 12.0 } else { 9f32.min(wide / 3.0).max(3.0) };
            let (wa_, wb_) = (own(left), own(right));
            let (oa, ob) = ((left / 2.0).min(wa_), (right / 2.0).min(wb_));
            let qa = r(xa - oa + if left < 1.0 { 1.0 } else { 0.0 }, t.y - 3.0, wa_, t.h + 6.0);
            let qb = r(xb + ob - wb_ - if right < 1.0 { 1.0 } else { 0.0 }, t.y - 3.0, wb_, t.h + 6.0);
            if left < 1.0 {
                c.fill(r(xa - 1.0, t.y - 3.0, 2.0, t.h + 6.0), 0.0, WELL);
            }
            let ends = [(qa, left, if i == 0 { Act::TrimA } else { Act::End(i, false) }), (qb, right, if i + 1 == count { Act::TrimB } else { Act::End(i, true) })];
            let light = mix(C(0x7c7c7c, 1.0), WHITE, me);
            // Zoomed in, the frame ends with the picture.
            let (l0, l1) = (if xa < t.x - 0.5 { t.x } else { qa.x + qa.w / 2.0 }, if xb > t.right() + 0.5 { t.right() } else { qb.x + qb.w / 2.0 });
            c.fill(r(l0, t.y - 3.0, (l1 - l0).max(0.0), 2.0), 0.0, light);
            c.fill(r(l0, t.bottom() + 1.0, (l1 - l0).max(0.0), 2.0), 0.0, light);
            for (q, room, a) in ends {
                // Some room around it, but never over the end of the next part.
                let (more, less) = ((room / 2.0 - q.w).within(0.0, 4.0), 3f32.min(wide / 6.0));
                let b = if matches!(a, Act::TrimA | Act::End(_, false)) { r(q.x - more, q.y - 3.0, q.w + more + less, q.h + 6.0) } else { r(q.x - less, q.y - 3.0, q.w + more + less, q.h + 6.0) };
                let there = b.right() > t.x - 13.0 && b.x < t.right() + 13.0;
                let k = if there { self.lit(b, &a).min(1.0) } else { 0.0 };
                c.fill(q, 4f32.min(q.w / 2.0), mix(light, WHITE, k));
                if q.w > 5.0 {
                    let g = 5.0 * k;
                    c.fill(r(q.x + q.w / 2.0 - 1.0, q.y + q.h / 2.0 - 7.0 - g, 2.0, 14.0 + 2.0 * g), 1.0, C(0x4a4a4a, 1.0));
                }
            }
        }
        // Where the playhead was before the user took an end. The end holds on to it.
        let pull = self.down.as_ref().and_then(|d| self.end_of(&d.0));
        if pull.is_some() {
            let x = fx((self.grab.1 / len) as f32);
            if x >= t.x && x <= t.right() {
                c.fill(r(x - 0.5, t.y - 7.0, 1.0, t.h + 14.0), 0.0, wa(0.6));
            }
        }
        let (pos, ms) = self.position();
        let px = fx(self.mo.px("mark", (pos / len) as f32 * 1e6, ms) / 1e6);
        let px = if zoomed { px } else { px.min(t.right() - 1.0).max(t.x + 1.0) };
        if pull.is_none() && px > t.x - 1.0 && px < t.right() + 1.0 {
            c.fill(r(px - 2.0, t.y - 5.0, 4.0, t.h + 10.0), 2.0, C(0, 0.55));
            c.fill(r(px - 1.0, t.y - 6.0, 2.0, t.h + 11.0), 1.0, WHITE);
            c.fill(r(px - 5.0, t.y - 11.0, 10.0, 7.0), 3.0, WHITE);
        }
        if zoomed {
            c.unclip();
        }
        // Zoomed in: which part of the clip this is.
        let k = self.mo.on("pan", self.look != (0.0, 1.0), 34.0);
        if k > 0.0 {
            let b = r(t.x, t.bottom() + 7.0, t.w, 3.0);
            let was = std::mem::replace(&mut self.ghost, self.look == (0.0, 1.0));
            let l = self.lit(r(b.x, b.y - 2.0, b.w, 7.0), &Act::Pan).min(1.0);
            self.ghost = was;
            c.fill(b, 1.5, wa(0.08 * k));
            let (x0, x1) = (b.x + b.w * self.seen.0 as f32, b.x + b.w * self.seen.1 as f32);
            c.fill(r(x0, b.y, (x1 - x0).max(12.0), b.h), 1.5, wa((0.45 + 0.4 * l) * k));
        }
        // A small text over the timeline, at `x`.
        let label = |x: f32, w: f32, y: f32, k: f32, s: &str| {
            let q = r((x - w / 2.0).min(t.right() - w).max(t.x), y, w, 26.0);
            c.group(k, 5.0 * (1.0 - k), 1.0, q, || {
                c.fill(q, SMALL, POPUP);
                c.ring(q.grow(-0.5), SMALL - 0.5, wa(0.2), 1.0);
                c.text(s, r(q.x, q.y - 0.5, q.w, q.h), 12.5, true, Al::C, WHITE);
            });
        };
        // How long the part is that the user pulls.
        if let Some((i, end)) = pull {
            let p = self.pieces[i];
            let s = format!("{:.2} s", F(p.b - p.a));
            let w = c.g.text_width(&s, 12.5, true) + 18.0;
            label(fx(((if end { p.b } else { p.a }) / len) as f32), w, t.y - 38.0, 1.0, &s);
        }

        // The loudness at the mouse.
        if l > 0.0 {
            let s = format!("{:.0} %", F(self.gain as f64 * 100.0));
            let w = c.g.text_width("200 %", 12.5, true) + 18.0;
            label(self.mouse.0, w, t.y - 36.0, l, &s);
        }

        let y = p.bottom() - 16.0 - 34.0;
        let hide = if self.s.column { icons::LAYOUT_SIDEBAR_LEFT_COLLAPSE } else { icons::LAYOUT_SIDEBAR_LEFT_EXPAND };
        self.icon_button(c, r(p.x + pad, y, 34.0, 34.0), hide, Act::Column);
        let p = r(p.x + 40.0, p.y, p.w - 40.0, p.h);
        self.plain(c, r(p.x + pad, y, 34.0, 34.0), (icons::PLAYER_PLAY_FILLED, icons::PLAYER_PAUSE_FILLED), playing, 26.0, Act::Play);
        let now = clock(pos.min(len).floor());
        let nw = c.g.text_width(&now, 13.0, true);
        c.text(&now, r(p.x + pad + 46.0, y - 0.5, nw + 4.0, 34.0), 13.0, true, Al::L, TEXT);
        let all = format!("/ {}", clock(self.length()));
        c.text(&all, r(p.x + pad + 52.0 + nw, y - 0.5, 90.0, 34.0), 13.0, false, Al::L, SUB);
        // The loudness of each sound. The icon is white when something is changed.
        let b = r(p.x + pad + 58.0 + nw + c.g.text_width(&all, 13.0, false), y, 34.0, 34.0);
        self.sound_at = b;
        self.icon_button(c, b, icons::VOLUME, Act::SoundMenu);
        // Another loudness than the original. A click sets it back.
        let on = self.gain != 1.0;
        let gk = self.mo.on("gainset", on, 34.0);
        if gk > 0.0 {
            let was = std::mem::replace(&mut self.ghost, !on);
            let s = format!("{:.0} %", F(self.gain as f64 * 100.0));
            let b = r(b.right() + 4.0, y + 1.0, 62.0, 32.0);
            c.group(gk, 0.0, 0.9 + 0.1 * gk, b, || self.button(c, b, None, &s, Act::GainReset, false));
            self.ghost = was;
        }
        // Split at the playhead. After a split, a button for the part there.
        let q = r(b.right() + 4.0 + 66.0 * gk, y, 34.0, 34.0);
        let can = self.can_split();
        let k = self.mo.on("cansplit", can, 34.0);
        let was = std::mem::replace(&mut self.ghost, !can);
        c.group(0.35 + 0.65 * k, 0.0, 1.0, q, || self.icon_button(c, q, icons::SCISSORS, Act::Split));
        self.ghost = was;
        let (gap, part) = (self.gap_here().is_some(), self.piece_here().is_some() && self.pieces.len() > 1);
        let on = !self.saving && self.down.as_ref().map_or(true, |d| self.end_of(&d.0).is_none()) && (gap || part);
        if on {
            self.part_stays = part;
        }
        let k = self.mo.on("part", on, 34.0);
        if k > 0.0 {
            let was = std::mem::replace(&mut self.ghost, !on);
            let s = if self.part_stays { "Remove part" } else { "Put back" };
            let w = self.mo.px("partw", c.g.text_width(s, 13.0, true) + 26.0, 34.0);
            let b = r(q.right() + 6.0, y + 1.0, w, 32.0);
            let a = if self.part_stays { Act::PartGone } else { Act::PartBack };
            c.group(k, 0.0, 0.9 + 0.1 * k, b, || self.button(c, b, None, s, a, false));
            self.ghost = was;
        }

        // "Save" comes in when there is something to save, and the icons make room.
        let cut = self.is_changed();
        let s = if self.saving { "Saving".to_string() } else if self.is_cut() { format!("Save {}", clock(long(&self.kept()).max(0.0))) } else { "Save".to_string() };
        let w = c.g.text_width(&s, 13.0, true) + 52.0;
        let k = self.mo.on("cut", cut, 42.0);
        let right = p.right() - pad;
        // While the icons move they do not react. Else a fast click on "Save" could hit another button.
        self.ghost = k != cut as u32 as f32;
        let mut x = right - (w + 10.0) * k;
        x -= 36.0;
        self.discord_icon(c, r(x, y, 34.0, 34.0), &path);
        for (ic, a) in [(icons::MAXIMIZE, Act::Full), (icons::FOLDER, Act::Show(path.clone())), (icons::TRASH, Act::Delete(path.clone()))] {
            x -= 36.0;
            self.icon_button(c, r(x, y, 34.0, 34.0), ic, a);
        }
        self.ghost = false;
        if k > 0.0 {
            let b = r(right - w, y, w, 34.0);
            self.save_at = b;
            self.ghost = !cut || self.saving;
            c.group(k * if self.saving { 0.6 } else { 1.0 }, 0.0, 0.92 + 0.08 * k, b, || self.button(c, b, Some(icons::DOWNLOAD), &s, Act::SaveMenu, true));
            self.ghost = false;
        }
    }

    /// One part of the clip names. A part that is on is bright and has a check mark.
    unsafe fn chip(&mut self, c: &Canvas, right: f32, y: f32, text: &str, on: bool, a: Act) -> f32 {
        let tw = c.g.text_width(text, 13.0, true);
        let k = self.lit(r(right - tw - 24.0, y, tw + 24.0, 32.0), &a);
        let s = self.mo.on(("chip", &a), on, 34.0);
        let w = tw + 24.0 + 20.0 * s;
        let b = r(right - w, y, w, 32.0);
        c.sunk(b, SMALL);
        c.tint(b, SMALL, 0.06 * s);
        c.ring(b.grow(-0.5), SMALL - 0.5, wa(0.03 + 0.1 * k.min(1.0) + 0.14 * s), 1.0);
        if s > 0.0 {
            let q = r(b.x + 10.0, b.y, 16.0, b.h);
            c.group(s, 0.0, 0.5 + 0.5 * s, q, || {
                c.icon_text(icons::CHECK, q, 13.0, true, WHITE);
            });
        }
        c.text(text, r(b.right() - 12.0 - tw, b.y - 0.5, tw + 2.0, b.h), 13.0, true, Al::L, mix(SUB, WHITE, k.max(s)));
        b.x
    }

    unsafe fn seg(&mut self, c: &Canvas, right: f32, y: f32, list: &[(u32, &str)], now: u32, act: &dyn Fn(u32) -> Act) {
        self.seg_in(c, right, y, list, now, act, f32::MAX)
    }

    /// `room` = the most width it can have. With little room the parts come closer together.
    unsafe fn seg_in(&mut self, c: &Canvas, right: f32, y: f32, list: &[(u32, &str)], now: u32, act: &dyn Fn(u32) -> Act, room: f32) {
        let text: Vec<f32> = list.iter().map(|x| c.g.text_width(x.1, 12.5, true)).collect();
        let pad = ((room - 6.0 - text.iter().sum::<f32>()) / list.len() as f32).within(5.0, 22.0).floor();
        let ws: Vec<f32> = text.iter().map(|t| t + pad).collect();
        let w: f32 = ws.iter().sum::<f32>() + 6.0;
        let b = r(right - w, y, w, 32.0);
        c.sunk(b, SMALL);
        // The mark glides to the new choice.
        let at = list.iter().position(|e| e.0 == now);
        let i = at.unwrap_or(0);
        let there = self.mo.on(("segon", act(0)), at.is_some(), 36.0);
        let mx = self.mo.px(("segx", act(0)), ws[..i].iter().sum::<f32>(), 36.0);
        let mw = self.mo.px(("segw", act(0)), ws[i], 36.0);
        c.group(there, 0.0, 1.0, b, || c.flat(r(b.x + 3.0 + mx, b.y + 3.0, mw, 26.0), SMALL - 1.0, CHOSEN));
        let mut x = b.x + 3.0;
        for (i, (v, t)) in list.iter().enumerate() {
            let q = r(x, b.y + 3.0, ws[i], 26.0);
            let on = *v == now;
            let k = self.lit(q, &act(*v));
            let s = self.mo.on(("seg", act(*v)), on, 36.0);
            c.text(t, r(q.x, q.y - 0.5, q.w, q.h), 12.5, on, Al::C, mix(SUB, WHITE, k.max(s)));
            x += ws[i];
        }
    }

    unsafe fn switch(&mut self, c: &Canvas, right: f32, y: f32, on: bool, a: Act) {
        let b = r(right - 44.0, y + 4.0, 44.0, 24.0);
        let h = self.lit(b.grow(4.0), &a).min(1.0);
        let k = self.mo.on(("switch", &a), on, 36.0);
        c.sunk(b, 12.0);
        c.fill(b, 12.0, wa(0.06));
        c.ring(b.grow(-0.5), 11.5, wa(0.2 * h), 1.0);
        c.fill(b, 12.0, C(mix(C(0xe6e6e6, 1.0), WHITE, h).0, k));
        // The knob gets a little longer while it moves.
        let long = 5.0 * (k * (1.0 - k)) * 4.0;
        let x = b.x + 12.0 + 20.0 * k;
        c.fill(r(x - 8.0 - long / 2.0, b.y + 4.0, 16.0 + long, 16.0), 8.0, mix(SUB, INK, k));
    }

    /// The last line of a list. `line` = how much of the thin line above it is there.
    unsafe fn add_line(&mut self, c: &Canvas, q: R, text: &str, a: Act, line: f32) {
        let k = self.lit(q, &a);
        c.fill(q, 0.0, wa(0.035 * k));
        c.fill(r(q.x + 16.0, q.y, q.w - 32.0, 1.0), 0.0, wa(0.09 * line));
        let col = mix(SUB, WHITE, k);
        c.icon_text(icons::PLUS, r(q.x + 18.0, q.y, 32.0, q.h), 13.5, false, col);
        c.text(text, r(q.x + 46.0, q.y - 0.5, 200.0, q.h), 13.5, false, Al::L, col);
    }

    /// One line for each key: the key, its clip length and a cross. `first` is the place of the first line.
    unsafe fn key_lines(&mut self, c: &Canvas, first: R, keys: &[settings::Key]) {
        let (x, w) = (first.x, first.w);
        let ids = self.key_ids.clone();
        let one = self.mo.on("keyone", keys.len() == 1, 36.0);
        // First the last line: while the lines move, a new line is on top of it and gets the clicks.
        if keys.len() < settings::KEYS {
            let y = self.mo.px("keyadd", first.y + self.scroll + keys.len() as f32 * first.h, 36.0) - self.scroll;
            let q = r(x, y, w, first.h);
            self.add_line(c, q, "Add a length", Act::KeyAdd, 1.0);
        }
        for (i, (k, id)) in keys.iter().zip(ids).enumerate() {
            let y = self.mo.px(("keyy", id), first.y + self.scroll + i as f32 * first.h, 36.0) - self.scroll;
            let a = self.mo.enter(("keyin", id), if i == 0 { -1.0 } else { 0.0 }, 36.0);
            let q = r(x, y, w, first.h);
            c.group(a, 0.0, 1.0, q, || {
                if i > 0 {
                    c.fill(r(x + 16.0, y, w - 32.0, 1.0), 0.0, wa(0.09));
                }
                let cy = y + 10.0;
                let wait = self.capture_key == Some(i);
                let t = if wait { "Key or mouse".to_string() } else { k.name() };
                let kw = self.mo.px(("keyw", id), (c.g.text_width(&t, 13.0, true) + 28.0).max(56.0), 36.0);
                // The sign goes away when the line has not enough room for it.
                let wide = w >= 560.0;
                if wide {
                    c.icon_text(icons::KEYBOARD, r(x + 18.0, y, 32.0, q.h), 13.5, false, TEXT);
                }
                let b = r(x + if wide { 46.0 } else { 12.0 }, cy, kw, 32.0);
                self.button(c, b, None, &t, Act::Hotkey(i), false);
                let on = self.mo.on(("keyring", id), wait, 36.0);
                c.ring(b.grow(-0.5), SMALL - 0.5, wa(0.6 * on), 1.0);
                // Another program has this key.
                let bad = self.mo.on(("keyred", id), self.keys_bad >> i & 1 == 1 && !wait, 36.0);
                c.ring(b.grow(-0.5), SMALL - 0.5, C(RED.0, 0.9 * bad), 1.0);
                // One key must stay, so a single line has no cross.
                let right = x + w - 12.0;
                let was = self.ghost;
                self.ghost |= keys.len() == 1;
                let g = r(right - 30.0, cy, 32.0, 32.0);
                c.group(1.0 - one, 0.0, 1.0, g, || self.icon_button(c, g, icons::X, Act::KeyGone(i)));
                self.ghost = was;
                let right = right - 36.0 * (1.0 - one);
                self.length_box(c, right, cy, (i, id), k.seconds, right - b.right() - 8.0);
            });
        }
    }

    /// The games that the user added, and the line that adds one.
    unsafe fn game_lines(&mut self, c: &Canvas, first: R, list: &[(String, String)]) {
        let (x, w) = (first.x, first.w);
        // As in `key_lines`: a new line comes on top of the last one.
        let y = self.mo.px("gameadd", first.y + self.scroll + list.len() as f32 * first.h, 36.0) - self.scroll;
        let q = r(x, y, w, first.h);
        self.games_at = q;
        let line = self.mo.on("gameline", !list.is_empty(), 36.0);
        self.add_line(c, q, "Add a missing game", Act::GameMenu, line);
        for (i, (exe, name)) in list.iter().enumerate() {
            let y = self.mo.px(("gamey", exe), first.y + self.scroll + i as f32 * first.h, 36.0) - self.scroll;
            let a = self.mo.enter(("gamein", exe), if self.is_new() { -1.0 } else { 0.0 }, 36.0);
            let q = r(x, y, w, first.h);
            c.group(a, 0.0, 1.0, q, || {
                if i > 0 {
                    c.fill(r(x + 16.0, y, w - 32.0, 1.0), 0.0, wa(0.09));
                }
                c.icon_text(icons::DEVICE_GAMEPAD_2, r(x + 18.0, y, 32.0, q.h), 13.5, false, TEXT);
                let cross = r(x + w - 42.0, y + 10.0, 32.0, 32.0);
                self.icon_button(c, cross, icons::X, Act::GameGone(i));
                // The name is a text field. Next to it is the file.
                let b = r(x + 46.0, y + 10.0, ((w - 100.0) * 0.6).floor(), 32.0);
                let typing = matches!(self.field, Some((_, Field::Game(n))) if n == i);
                let l = self.lit(b, &Act::GameName(i)).min(1.0);
                let t = self.mo.on(("gamering", exe), typing, 36.0);
                c.sunk(b, SMALL);
                c.ring(b.grow(-0.5), SMALL - 0.5, wa((0.2 * l).max(0.45 * t)), 1.0);
                let line = r(b.x + 11.0, b.y, b.w - 22.0, b.h);
                if typing {
                    self.input(c, b, line, (13.0, false, false), "Name of the game", "");
                } else {
                    c.text(name, r(line.x, line.y - 0.5, line.w, line.h), 13.0, false, Al::L, TEXT);
                }
                let file = exe.rsplit('\\').next().unwrap_or("");
                c.text(file, r(b.right() + 10.0, y - 0.5, cross.x - 6.0 - b.right() - 10.0, q.h), 13.0, false, Al::R, SUB);
            });
        }
    }

    /// The programs with their own sound track, and the line that adds one.
    unsafe fn program_lines(&mut self, c: &Canvas, first: R, list: &[(String, String)]) {
        let (x, w) = (first.x, first.w);
        let y = self.mo.px("programadd", first.y + self.scroll + list.len() as f32 * first.h, 36.0) - self.scroll;
        let q = r(x, y, w, first.h);
        if list.len() < crate::audio::PROGRAMS {
            self.programs_at = q;
            self.add_line(c, q, "Add a program", Act::ProgramMenu, 1.0);
        }
        for (i, (exe, name)) in list.iter().enumerate() {
            let y = self.mo.px(("programy", exe), first.y + self.scroll + i as f32 * first.h, 36.0) - self.scroll;
            let a = self.mo.enter(("programin", exe), if self.is_new() { -1.0 } else { 0.0 }, 36.0);
            let q = r(x, y, w, first.h);
            c.group(a, 0.0, 1.0, q, || {
                c.fill(r(x + 16.0, y, w - 32.0, 1.0), 0.0, wa(0.09));
                c.icon_text(icons::VOLUME, r(x + 18.0, y, 32.0, q.h), 13.5, false, TEXT);
                let cross = r(x + w - 42.0, y + 10.0, 32.0, 32.0);
                self.icon_button(c, cross, icons::X, Act::ProgramGone(i));
                let half = ((w - 100.0) * 0.6).floor();
                c.text(name, r(x + 46.0, y - 0.5, half, q.h), 13.5, false, Al::L, TEXT);
                let file = exe.rsplit('\\').next().unwrap_or("");
                c.text(file, r(x + 56.0 + half, y - 0.5, cross.x - 6.0 - x - 56.0 - half, q.h), 13.0, false, Al::R, SUB);
            });
        }
    }

    /// The lengths of one key. "Custom" changes the row into a slider with a field for the value.
    unsafe fn length_box(&mut self, c: &Canvas, right: f32, y: f32, (i, id): (usize, u32), seconds: u32, room: f32) {
        const VALUE: f32 = 78.0;
        let typing = matches!(self.field, Some((_, Field::Length(n))) if n == i);
        let t = self.mo.on(("spanopen", id), typing, 40.0);
        // The last part is for each other length, and shows it.
        let known = LENGTHS.iter().position(|l| l.0 == seconds);
        let own = if known.is_some() { "Custom".to_string() } else { length_short(seconds) };
        let mut list = LENGTHS.to_vec();
        list.push((0, &own));
        let text: Vec<f32> = list.iter().map(|x| c.g.text_width(x.1, 12.5, true)).collect();
        let pad = ((room - 6.0 - text.iter().sum::<f32>()) / list.len() as f32).within(5.0, 22.0).floor();
        let ws: Vec<f32> = text.iter().map(|t| t + pad).collect();
        let on = known.unwrap_or(list.len() - 1);
        let full = ws.iter().sum::<f32>() + 6.0;
        let w = self.mo.px(("spanw", id), if typing { full.max(room.min(340.0)) } else { full }, 36.0);
        let b = r(right - w, y, w, 32.0);
        c.sunk(b, SMALL);
        // The mark of the chosen length glides to the right side and is the field for the value there.
        let (tx, tw) = if typing { (w - 6.0 - VALUE, VALUE) } else { (ws[..on].iter().sum::<f32>(), ws[on]) };
        let mx = self.mo.px(("spanx", id), tx, 36.0).min(w - 6.0);
        let mw = self.mo.px(("spanm", id), tw, 36.0).min(w - 6.0 - mx);
        let m = r(b.x + 3.0 + mx, b.y + 3.0, mw, 26.0);
        c.flat(m, SMALL - 1.0, CHOSEN);
        c.ring(m.grow(-0.5), SMALL - 1.5, wa(0.45 * t), 1.0);
        let was = self.ghost;
        if t < 1.0 {
            self.ghost = was || typing;
            // First the lengths go, then the slider comes, so the two are never mixed.
            c.group(1.0 - 1.8 * t, 0.0, 1.0, b, || {
                let mut x = b.x + 3.0;
                for (n, (v, name)) in list.iter().enumerate() {
                    let q = r(x, b.y + 3.0, ws[n], 26.0);
                    let k = self.lit(q, &Act::Length(i, *v));
                    let s = self.mo.on(("spanon", id, *v), n == on, 36.0);
                    // An own length stays in its mark and glides with it.
                    if t == 0.0 || known.is_some() || *v != 0 {
                        c.text(name, r(q.x, q.y - 0.5, q.w, q.h), 12.5, n == on, Al::C, mix(SUB, WHITE, k.max(s)));
                    }
                    x += ws[n];
                }
            });
        }
        if t > 0.0 {
            self.ghost = was || !typing;
            let come = (1.8 * t - 0.8).within(0.0, 1.0);
            c.group(come, 0.0, 1.0, b, || {
                let track = r(b.x + 18.0, b.y + 14.0, w - VALUE - 6.0 - 36.0, 4.0);
                // The knob stops at each step, but it glides there.
                self.slider(c, track, settings::stop_place(&settings::stops(), self.ink.seconds), 9.0, Act::Span(i), if self.is_down(&Act::Span(i)) { 16.0 } else { 36.0 });
            });
            c.group(if known.is_some() { come } else { 1.0 }, 0.0, 1.0, b, || {
                if typing {
                    let line = r(m.x + 8.0, m.y, m.w - 16.0, m.h);
                    let plain = !self.ink.text.is_empty() && self.ink.text.iter().all(|c| (48..58).contains(c));
                    self.input(c, m, line, (12.5, true, true), "1:30", if plain { " s" } else { "" });
                } else {
                    c.text(&length_short(self.ink.seconds), r(m.x, m.y - 0.5, m.w, m.h), 12.5, true, Al::C, TEXT);
                }
            });
        }
        self.ghost = was;
    }

    /// The text of the open field in `b`, with its selection and caret. `all` is the whole field, for the mouse.
    /// `font` = size, bold, in the middle. `unit` is grey text after it.
    unsafe fn input(&mut self, c: &Canvas, all: R, b: R, font: (f32, bool, bool), hint: &str, unit: &str) {
        let Some((_, f)) = self.field else { return };
        let (size, bold, middle) = font;
        let words = String::from_utf16_lossy(&self.ink.text);
        let at = |p: u32| c.g.text_at(&self.ink.text, size, bold, p);
        let (caret, from, to) = (at(self.ink.caret), at(self.ink.sel.0), at(self.ink.sel.1));
        let width = c.g.text_width(&words, size, bold);
        let more = if unit.is_empty() { 0.0 } else { c.g.text_width(unit, size, bold) };
        let over = (width + more + 2.0 - b.w).max(0.0);
        // A long text moves so far that the caret is in view.
        self.ink.scroll = self.ink.scroll.min(caret).max(caret + 2.0 - b.w).within(0.0, over);
        let scroll = self.mo.px(("inkscroll", f), self.ink.scroll, 18.0);
        let x = if middle && over == 0.0 { b.x + (b.w - width - more) / 2.0 } else { b.x - scroll };
        (self.ink.at, self.ink.left, self.ink.font) = (all, x, (size, bold));
        let mid = b.y + b.h / 2.0;
        c.clip(r(b.x - 2.0, b.y, b.w + 4.0, b.h), 0.0);
        let on = self.mo.on(("inksel", f), from != to, 20.0);
        let (l, rr) = (self.mo.px(("inkfrom", f), from, 14.0), self.mo.px(("inkto", f), to, 14.0));
        c.fill(r(x + l - 1.0, mid - 9.5, rr - l + 2.0, 19.0), 2.0, wa(0.26 * on));
        if words.is_empty() {
            c.text(hint, r(b.x, b.y - 0.5, b.w, b.h), size, bold, if middle { Al::C } else { Al::L }, SUB);
        }
        c.text(&words, r(x, b.y - 0.5, width + 4.0, b.h), size, bold, Al::L, TEXT);
        c.text(unit, r(x + width, b.y - 0.5, more + 4.0, b.h), size, bold, Al::L, SUB);
        let shine = self.mo.to(("inkblink", f), 1.0, !self.ink.off as u32 as f32, 45.0) * (1.0 - on);
        let cx = self.mo.px(("inkcaret", f), caret, 12.0);
        c.fill(r(x + cx, mid - 8.5, 1.5, 17.0), 0.75, C(WHITE.0, shine));
        c.unclip();
    }

    /// The screens at their places, as in the settings of Windows. The recorded one is bright.
    unsafe fn screen_tiles(&mut self, c: &Canvas, b: R) {
        c.fill(b, SMALL, wa(0.03));
        let list = self.screens.clone();
        if list.is_empty() {
            c.text("No screen found", b, 13.0, false, Al::C, SUB);
            return;
        }
        let side = |f: &dyn Fn(&screens::Screen) -> i32, max: bool| list.iter().map(f).reduce(|a, b| if max { a.max(b) } else { a.min(b) }).unwrap() as f32;
        let (x0, y0) = (side(&|s| s.at.0, false), side(&|s| s.at.1, false));
        let (x1, y1) = (side(&|s| s.at.0 + s.at.2, true), side(&|s| s.at.1 + s.at.3, true));
        // One screen alone does not fill the box.
        let k = ((b.w - 28.0) / (x1 - x0)).min((b.h - 24.0) / (y1 - y0)).min(0.09);
        let (left, top) = (b.x + (b.w - (x1 - x0) * k) / 2.0, b.y + (b.h - (y1 - y0) * k) / 2.0);
        let now = self.screen_now().map(|s| s.id.clone());
        for s in &list {
            let (x, y) = (left + (s.at.0 as f32 - x0) * k, top + (s.at.1 as f32 - y0) * k);
            let q = r(x + 2.0, y + 2.0, s.at.2 as f32 * k - 4.0, s.at.3 as f32 * k - 4.0);
            let l = self.lit(q, &Act::Screen(s.id.clone()));
            let on = self.mo.on(("screen", &s.id), now.as_ref() == Some(&s.id), 36.0);
            c.flat(q, SMALL, l.min(1.0) * (1.0 - on));
            c.group(on, 0.0, 1.0, q, || c.fill(q, SMALL, C(0xe6e6e6, 1.0)));
            let (ink, sub) = (mix(TEXT, INK, on), mix(SUB, C(0x4a4a4a, 1.0), on));
            // The number, and below it the name when it fits.
            let names = q.h >= 62.0 && q.w >= 90.0;
            let up = if names { 11.0 } else { 0.0 };
            c.text(s.number(), r(q.x, q.y - up - 0.5, q.w, q.h), 20.0, true, Al::C, ink);
            if names {
                let t = if s.model.is_empty() { format!("{} x {}", s.at.2, s.at.3) } else { s.model.clone() };
                c.text(&t, r(q.x + 6.0, q.y + q.h / 2.0 + 4.0, q.w - 12.0, 18.0), 11.5, false, Al::C, sub);
            }
        }
    }

    /// The button that shows a sound device and opens the menu with all of them.
    unsafe fn device_button(&mut self, c: &Canvas, b: R, mic: bool) {
        self.device_at[mic as usize] = b;
        let want = if mic { &self.s.mic_device } else { &self.s.sound_device };
        let name = match &self.devices {
            _ if want.is_empty() => "Same as Windows".to_string(),
            Some(d) => d[mic as usize].iter().find(|d| d.0 == *want).map_or("Not connected, same as Windows".into(), |d| d.1.clone()),
            None => String::new(),
        };
        self.menu_button(c, b, &name, &Act::DeviceMenu(mic));
    }

    /// The same for the video encoders.
    unsafe fn encoder_button(&mut self, c: &Canvas, b: R) {
        self.encoder_at = b;
        let want = &self.s.encoder;
        let name = match &self.encoders {
            _ if want.is_empty() => "Automatic".to_string(),
            Some(l) if !l[self.format()].0.contains(want) => "Not on this PC, so automatic".into(),
            _ => encoder_name(want),
        };
        self.menu_button(c, b, &name, &Act::EncoderMenu);
    }

    /// A button that opens a menu below it.
    unsafe fn menu_button(&mut self, c: &Canvas, b: R, name: &str, act: &Act) {
        let k = self.lit(b, act);
        c.group(1.0, 0.0, 1.0 - 0.03 * (k - 1.0).max(0.0), b, || {
            c.flat(b, SMALL, k);
            c.text(name, r(b.x + 12.0, b.y - 0.5, b.w - 44.0, b.h), 13.0, true, Al::L, TEXT);
            c.icon_text(icons::CHEVRON_DOWN, r(b.right() - 26.0, b.y, 16.0, b.h), 13.0, true, TEXT);
        });
    }

    /// The technical values: what the recorder does now.
    unsafe fn values(&mut self, c: &Canvas, p: R) {
        const ROW: f32 = 38.0;
        const HEAD: f32 = 32.0;
        let all = (p.w - 56.0).min(1320.0);
        let w = ((all - 24.0) / 2.0).floor();
        let left = p.x + ((p.w - all) / 2.0).round();
        let top = p.y + 16.0 - self.scroll;
        self.icon_button(c, r(left - 6.0, top, 34.0, 34.0), icons::ARROW_LEFT, Act::Back);
        c.text("Technical values", r(left + 36.0, top - 0.5, 300.0, 34.0), 15.0, true, Al::L, TEXT);
        let first = top + 50.0;
        let mut ys = [first; 2];
        for (n, (col, head, rows)) in self.value_rows().into_iter().enumerate() {
            let (x, y) = (left + col as f32 * (w + 24.0), ys[col] + HEAD);
            let b = r(x, y, w, rows.len() as f32 * ROW);
            let a = self.mo.enter(("values", n), if self.is_new() { 12.0 * n as f32 } else { -1.0 }, 36.0);
            c.group(a, 30.0 * (1.0 - a), 1.0, r(x, y - HEAD, w, b.h + HEAD), || {
                c.text(head, r(x + 2.0, y - HEAD, w, 22.0), 14.0, true, Al::L, TEXT);
                c.sheet(b);
                for (i, (name, v)) in rows.iter().enumerate() {
                    let ry = y + i as f32 * ROW;
                    if i > 0 {
                        c.fill(r(x + 16.0, ry, w - 32.0, 1.0), 0.0, wa(0.09));
                    }
                    let nw = c.g.text_width(name, 13.0, false) + 12.0;
                    c.text(name, r(x + 16.0, ry - 0.5, nw, ROW), 13.0, false, Al::L, SUB);
                    c.text(v, r(x + 16.0 + nw, ry - 0.5, w - 32.0 - nw, ROW), 13.0, false, Al::R, TEXT);
                }
            });
            ys[col] = b.bottom() + 24.0;
        }
        self.content = ys[0].max(ys[1]) - top + 16.0;
        self.scroll_bar(c, p, self.content, self.scroll);
    }

    /// Column, name and lines of each box.
    unsafe fn value_rows(&self) -> Vec<(usize, &'static str, Vec<(&'static str, String)>)> {
        let t = |k: &str| self.stats.get(k).cloned().unwrap_or_default();
        let v = |k: &str| num::read(&t(k)).unwrap_or(0.0);
        let (at, was) = &self.stats_at;
        let sec = self.stats_time.duration_since(*at).as_secs_f64();
        // The change per second since the last answer. The recorder writes its numbers two times per second.
        let per = |k: &str| was.get(k).and_then(|w| num::read(w)).map(|w| (v(k) - w) / sec).filter(|d| sec > 0.3 && *d >= 0.0);
        let rate = |k: &str, unit: &str| per(k).map_or("...".to_string(), |d| format!("{:.0} {unit}", F(d)));
        let mb = |b: f64| format!("{:.1} MB", F(b / 1e6));
        let none = |s: String| if s.is_empty() { "None".to_string() } else { s };
        let runs = v("w") > 0.0 && matches!(self.state, 1 | 2);
        let device = |id: String| {
            let name = self.devices.iter().flatten().flatten().find(|d| d.0 == id).map(|d| d.1.clone());
            name.unwrap_or(if id.is_empty() { "None".into() } else { "Unknown".into() })
        };
        let mut out = vec![];
        if runs {
            let screen = self.screens.iter().find(|s| s.name == t("screen"));
            out.push((0, "Screen", vec![
                ("Recorded screen", screen.map_or("Main screen".into(), |s| format!("{} {}", s.number(), s.model))),
                ("Size and rate", format!("{} x {}, {} Hz", t("src_w"), t("src_h"), t("hz"))),
                ("New images", rate("images", "per second")),
                ("Capture restarts", t("lost")),
            ]));
            let bits = per("bytes").map_or("...".to_string(), |b| format!("{:.1} Mbit/s", F(b * 8.0 / 1e6)));
            let limit = if v("limit") > 0.0 { format!("{:.1} Mbit/s", F(v("limit") / 1e6)) } else { "Set by the picture".into() };
            out.push((0, "Video", vec![
                ("Size of the clips", format!("{} x {}", t("w"), t("h"))),
                ("Frame rate", format!("{} of {}", per("frames").map_or("...".into(), |f| format!("{:.0}", F(f))), t("fps"))),
                ("Frames that the encoder got", rate("encoded", "per second")),
                ("Late frames", format!("{} of {}", t("late"), t("frames"))),
                ("Encoder", t("encoder")),
                ("Conversion", t("conversion")),
                ("Bitrate now", bits),
                ("Bitrate on average", limit),
            ]));
            let ring = v("ms").min(self.s.longest() as f64 * 1000.0) / 1000.0;
            out.push((1, "Replay", vec![
                ("Length now", format!("{:.0} s of {} s", F(ring), self.s.longest())),
                ("Video", mb(v("ring"))),
                ("Of that in RAM", mb(v("ram"))),
                ("Place", if v("disk") > 0.0 { "On the disk" } else { "In RAM" }.into()),
                ("Last save", if v("saved_bytes") > 0.0 { format!("{} in {} ms", mb(v("saved_bytes")), t("saved_ms")) } else { "None".into() }),
            ]));
            out.push((1, "Sound", vec![
                ("Desktop sound", if !self.s.wish().programs.is_empty() { "Only the chosen programs".into() } else if self.s.desktop_audio { device(t("sound_device")) } else { "Off".into() }),
                ("Microphone", if self.s.mic { device(t("mic_device")) } else { "Off".into() }),
                ("Sound tracks", format!("{}, {}", t("tracks"), mb(v("sound")))),
                ("Devices opened", t("opens")),
                ("Time corrections", t("jumps")),
            ]));
        }
        let mut last = vec![("Version", update::VERSION.to_string())];
        if self.stats.is_empty() {
            last.push(("Recorder", "Does not run".into()));
        } else {
            let state = match self.state { 1 => "Starts", 2 => "Records", 4 => "Paused", crate::app::WAITS => "Waits for a game", _ => "Cannot record now" };
            // Of all processor cores together, as in the Task Manager.
            let cores = std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
            last.extend([
                ("Recorder", state.to_string()),
                ("RAM", format!("{}, reserved {}", mb(v("working")), mb(v("private")))),
                ("Processor", per("cpu_ms").map_or("...".to_string(), |m| format!("{:.2} %", F(m / 10.0 / cores)))),
                ("Restarts after errors", none(t("fails"))),
            ]);
        }
        if let Some(free) = media::free_space(&self.s.folder) {
            last.push(("Free space for clips", size_name(free)));
        }
        out.push((if runs { 1 } else { 0 }, "Program", last));
        out
    }

    /// Two columns. In a small window the page scrolls.
    unsafe fn settings(&mut self, c: &Canvas, p: R) {
        const ROW: f32 = 52.0;
        const HEAD: f32 = 32.0;
        const SCREENS: f32 = 164.0;
        let all = (p.w - 56.0).min(1320.0);
        // A very small screen has one column.
        let two = p.w >= 1000.0;
        let w = if two { ((all - 24.0) / 2.0).floor() } else { all.min(660.0) };
        let left = p.x + ((p.w - if two { all } else { w }) / 2.0).round();
        let top = p.y + 24.0 - self.scroll;
        // Where the next box of each column starts.
        let mut ys = [top; 2];
        let s = self.s.clone();
        let near = |l: &[(u32, &str)], v: u32| l.iter().min_by_key(|e| (e.0 as i64 - v as i64).abs()).unwrap().0;
        let preset = settings::PRESETS.iter().find(|q| (q.2, q.3, settings::good_rate(q.2, q.3, q.4)) == (s.height, s.fps, s.bitrate)).map_or(9, |q| q.0);
        let typing = matches!(self.field, Some((_, Field::Text)));
        let (own, parts) = settings::name_parts(&s.name);
        // The row for the own text opens when that part is on.
        let own_on = typing || !own.is_empty();
        let open = self.mo.on("owntext", own_on, 36.0);
        // The box with the keys grows and shrinks with its lines.
        let keys = s.keys();
        while self.key_ids.len() < keys.len() {
            let id = self.key_ids.iter().max().map_or(0, |m| m + 1);
            self.key_ids.push(id);
        }
        self.key_ids.truncate(keys.len());
        let lines = keys.len() + (keys.len() < settings::KEYS) as usize;
        let keys_h = self.mo.px("keysh", lines as f32 * ROW, 36.0);
        let games_h = self.mo.px("gamesh", (s.games.len() + 1) as f32 * ROW, 36.0);
        let tracks = self.mo.on("tracks", s.desktop_audio, 36.0);
        let sound = self.mo.on("devsound", s.desktop_audio && !s.by_hand, 36.0);
        let programs = if s.desktop_audio && s.by_hand { (s.programs.len() + 1).min(crate::audio::PROGRAMS) } else { 0 };
        let programs_h = self.mo.px("programsh", programs as f32 * ROW, 36.0);
        let mic = self.mo.on("devmic", s.mic, 36.0);
        let spot = self.mo.on("popupspot", s.popup, 36.0);
        // Windows has no player for the chosen format.
        let lacks = self.encoders.as_ref().is_some_and(|l| !l[self.format()].1);
        let lack = self.mo.on("extension", lacks, 36.0);
        let groups: [(usize, &str, &[(&'static str, &str)]); 9] = [
            (0, "Clip lengths", &[(icons::KEYBOARD, "Keys")]),
            (0, "Recording", &[(icons::KEYBOARD, "Start and stop")]),
            (0, "Screen", &[("", "Screens"), (icons::SPARKLES, "Automatic"), (icons::DEVICE_GAMEPAD_2, "Only the game"), (icons::PLAYER_RECORD, "Only while a game runs")]),
            (0, "Video", &[(icons::GAUGE, "Preset"), (icons::DEVICE_DESKTOP, "Resolution"), ("", "4:3 games"), (icons::MOVIE, "Frame rate"), (icons::SPARKLES, "Bitrate"), (icons::FILE, "Format"), (icons::ALERT_TRIANGLE, "Extension"), (icons::SETTINGS, "Encoder"), (icons::STACK_2, "Replay")]),
            (0, "After a save", &[(icons::BELL, "Popup"), (icons::LAYOUT_SIDEBAR, "Popup position"), (icons::MUSIC, "Sound")]),
            (1, "Sound", &[(icons::VOLUME, "Desktop sound"), (icons::STACK_2, "Sound tracks"), (icons::HEADSET, "Sound device"), ("", "Programs"), (icons::MICROPHONE, "Microphone"), (icons::ADJUSTMENTS_HORIZONTAL, "Microphone device")]),
            (1, "Clips", &[(icons::TAG, "Clip names"), (icons::CURSOR_TEXT, "Text"), (icons::CALENDAR, "Date"), (icons::EYE, "Example"), (icons::FOLDER, "Folder"), (icons::DEVICE_GAMEPAD_2, "A folder for each game"), (icons::BRAND_DISCORD, "Discord limit"), (icons::CHART_BAR, "Used space"), (icons::DATABASE, "Storage limit")]),
            (1, "Games", &[(icons::DEVICE_GAMEPAD_2, "Games")]),
            (1, "Program", &[(icons::POWER, "Start with Windows"), (icons::BRAND_DISCORD, "Discord status"), (icons::REFRESH, "Look for updates"), (icons::DOWNLOAD, "Version"), (icons::CHART_BAR, "Technical values"), (icons::FILE_TEXT, "Log")]),
        ];
        for (n, (col, head, g)) in groups.into_iter().enumerate() {
            let col = if two { col } else { 0 };
            let (x, y) = (left + col as f32 * (w + 24.0), ys[col] + HEAD);
            let size = |name: &str| match name {
                "Text" => ROW * open,
                "Keys" => keys_h,
                "Games" => games_h,
                "Screens" => SCREENS,
                "Sound tracks" => ROW * tracks,
                "Sound device" => ROW * sound,
                "Programs" => programs_h,
                "Microphone device" => ROW * mic,
                "Popup position" => ROW * spot,
                "Extension" => ROW * lack,
                _ => ROW,
            };
            let b = r(x, y, w, g.iter().map(|q| size(q.1)).sum());
            // The boxes come in one after the other.
            let a = self.mo.enter(("group", n), if self.is_new() { 12.0 * n as f32 } else { -1.0 }, 36.0);
            c.group(a, 30.0 * (1.0 - a), 1.0, r(x, y - HEAD, w, b.h + HEAD), || {
            c.text(head, r(x + 2.0, y - HEAD, w, 22.0), 14.0, true, Al::L, TEXT);
            c.sheet(b);
            let mut next = y;
            for (i, (ic, name)) in g.iter().enumerate() {
                let ry = next;
                next += size(name);
                if *name == "Keys" {
                    c.clip(b, BIG);
                    self.key_lines(c, r(x, ry, w, ROW), &keys);
                    c.unclip();
                    continue;
                }
                if *name == "Games" {
                    c.clip(b, BIG);
                    self.game_lines(c, r(x, ry, w, ROW), &s.games);
                    c.unclip();
                    continue;
                }
                if *name == "Programs" {
                    if programs_h > 0.0 {
                        let was = std::mem::replace(&mut self.ghost, programs == 0);
                        c.clip(r(x, ry, w, programs_h), 0.0);
                        self.program_lines(c, r(x, ry, w, ROW), &s.programs);
                        c.unclip();
                        self.ghost = was;
                    }
                    continue;
                }
                if *name == "Text" {
                    if open > 0.0 {
                        let q = r(x + 130.0, ry + 10.0, w - 142.0, 32.0);
                        let was = std::mem::replace(&mut self.ghost, !own_on);
                        let l = self.lit(q, &Act::NameText).min(1.0);
                        self.ghost = was;
                        let t = self.mo.on("pattern", typing, 36.0);
                        c.group(open * open, -14.0 * (1.0 - open), 1.0, r(x, ry, w, ROW), || {
                            c.fill(r(x + 16.0, ry, w - 32.0, 1.0), 0.0, wa(0.09));
                            c.icon_text(ic, r(x + 18.0, ry, 32.0, ROW), 13.5, false, TEXT);
                            c.text(name, r(x + 46.0, ry - 0.5, 80.0, ROW), 13.5, false, Al::L, TEXT);
                            c.sunk(q, SMALL);
                            c.ring(q.grow(-0.5), SMALL - 0.5, wa((0.2 * l).max(0.45 * t)), 1.0);
                            let line = r(q.x + 11.0, q.y, q.w - 22.0, q.h);
                            if typing {
                                self.input(c, q, line, (13.0, false, false), "Your text", "");
                            } else {
                                c.text(&own, r(line.x, line.y - 0.5, line.w, line.h), 13.0, false, Al::L, TEXT);
                            }
                        });
                    }
                    continue;
                }
                if *name == "Screens" {
                    self.screen_tiles(c, r(x + 14.0, ry + 12.0, w - 28.0, SCREENS - 24.0));
                    continue;
                }
                // These rows open when the switch above them is on.
                let part = match *name {
                    "Sound tracks" => Some((tracks, s.desktop_audio)),
                    "Sound device" => Some((sound, s.desktop_audio && !s.by_hand)),
                    "Microphone device" => Some((mic, s.mic)),
                    "Popup position" => Some((spot, s.popup)),
                    "Extension" => Some((lack, lacks)),
                    _ => None,
                };
                if let Some((k, on)) = part {
                    if k > 0.0 {
                        let was = std::mem::replace(&mut self.ghost, !on);
                        c.group(k * k, -14.0 * (1.0 - k), 1.0, r(x, ry, w, ROW), || {
                            c.fill(r(x + 16.0, ry, w - 32.0, 1.0), 0.0, wa(0.09));
                            c.icon_text(ic, r(x + 18.0, ry, 32.0, ROW), 13.5, false, TEXT);
                            let text = match *name {
                                "Popup position" => "Position",
                                "Sound tracks" => "Tracks",
                                "Extension" => "Windows needs an extension to play it",
                                _ => "Device",
                            };
                            c.text(text, r(x + 46.0, ry - 0.5, w - 46.0, ROW), 13.5, false, Al::L, TEXT);
                            let (right, cy) = (x + w - 12.0, ry + 10.0);
                            if *name == "Popup position" {
                                let l: Vec<(u32, &str)> = settings::CORNERS.iter().enumerate().map(|(i, t)| (i as u32, *t)).collect();
                                self.seg_in(c, right, cy, &l, s.corner, &Act::Corner, w - 140.0);
                            } else if *name == "Sound tracks" {
                                self.seg(c, right, cy, &[(0, "Automatic"), (1, "Manual")], s.by_hand as u32, &Act::ByHand);
                                let t = match (s.by_hand, s.programs.is_empty()) {
                                    (true, true) => "Automatic until you add a program",
                                    (true, false) => "Only these programs",
                                    // Windows separates programs only in the sound of all devices together.
                                    _ if !s.sound_device.is_empty() => "One track with this device",
                                    _ => "Game, voice chat, other sounds",
                                };
                                let tw = right - 190.0 - x - 110.0;
                                if c.g.text_width(t, 13.0, false) <= tw {
                                    c.text(t, r(x + 110.0, ry - 0.5, tw, ROW), 13.0, false, Al::R, SUB);
                                }
                            } else if *name == "Extension" {
                                let bw = c.g.text_width("Get it", 13.0, true) + 28.0;
                                self.button(c, r(right - bw, cy, bw, 32.0), None, "Get it", Act::Extension, false);
                            } else {
                                self.device_button(c, r(right - DEVICE_W, cy, DEVICE_W, 32.0), *name == "Microphone device");
                            }
                        });
                        self.ghost = was;
                    }
                    continue;
                }
                if i > 0 {
                    c.fill(r(x + 16.0, ry, w - 32.0, 1.0), 0.0, wa(0.09));
                }
                c.icon_text(ic, r(x + 18.0, ry, 32.0, ROW), 13.5, false, TEXT);
                c.text(name, r(x + 46.0, ry - 0.5, 160.0, ROW), 13.5, false, Al::L, TEXT);
                let (right, cy) = (x + w - 12.0, ry + 10.0);
                match *name {
                    "Start and stop" => {
                        let (wait, key) = (self.capture_key == Some(RECORD_KEY), s.record());
                        // The cross takes the key away. Then the row has no cross.
                        let there = self.mo.on("reckey", key.is_some(), 36.0);
                        let was = std::mem::replace(&mut self.ghost, key.is_none());
                        let g = r(right - 30.0, cy, 32.0, 32.0);
                        c.group(there, 0.0, 1.0, g, || self.icon_button(c, g, icons::X, Act::RecordKeyGone));
                        self.ghost = was;
                        let t = if wait { "Key or mouse".to_string() } else { key.map_or("Set a key".to_string(), |k| k.name()) };
                        let bw = self.mo.px("reckeyw", (c.g.text_width(&t, 13.0, true) + 28.0).max(56.0), 36.0);
                        let b = r(right - 36.0 * there - bw, cy, bw, 32.0);
                        self.button(c, b, None, &t, Act::Hotkey(RECORD_KEY), false);
                        let ring = self.mo.on("reckeyring", wait, 36.0);
                        c.ring(b.grow(-0.5), SMALL - 0.5, wa(0.6 * ring), 1.0);
                        // Another program has this key.
                        let bad = self.mo.on("reckeyred", self.record_bad && key.is_some() && !wait, 36.0);
                        c.ring(b.grow(-0.5), SMALL - 0.5, C(RED.0, 0.9 * bad), 1.0);
                    }
                    "Preset" => {
                        let l: Vec<(u32, &str)> = settings::PRESETS.iter().map(|q| (q.0, q.1)).collect();
                        self.seg(c, right, cy, &l, preset, &Act::Preset)
                    }
                    "Clip names" => {
                        // Four parts that can be on or off. The own text has a field.
                        let mut bx = right;
                        for (i, t) in [(2, "Time"), (1, "Date"), (0, "Game")] {
                            bx = self.chip(c, bx, cy, t, parts[i], Act::Part(i as u32)) - 6.0;
                        }
                        self.chip(c, bx, cy, "Text", own_on, Act::Part(3));
                    }
                    "Example" => {
                        let n = settings::clip_name(&s.name, Some("Rocket League"), local(SystemTime::now()), s.date) + ".mp4";
                        c.text(&n, r(x + 150.0, ry - 0.5, right - x - 150.0, ROW), 13.0, false, Al::R, SUB);
                    }
                    "Automatic" => {
                        let lost = !s.screen.is_empty() && !self.screens.iter().any(|q| q.id == s.screen);
                        self.switch(c, right, cy, s.screen.is_empty(), Act::ScreenAuto);
                        let t = if lost {
                            "Your screen is off, so this is automatic now".to_string()
                        } else if s.screen.is_empty() {
                            self.screen_now().map_or(String::new(), |q| format!("Now screen {}", q.number()))
                        } else {
                            String::new()
                        };
                        c.text(&t, r(x + 130.0, ry - 0.5, right - 56.0 - x - 130.0, ROW), 13.0, false, Al::R, SUB);
                    }
                    "Only the game" => {
                        self.switch(c, right, cy, s.only_game, Act::OnlyGame);
                        let k = self.mo.on("onlygame", s.only_game, 36.0);
                        c.group(k, 0.0, 1.0, r(x, ry, w, ROW), || c.text("On each screen", r(x + 150.0, ry - 0.5, right - 56.0 - x - 150.0, ROW), 13.0, false, Al::R, SUB));
                    }
                    "Only while a game runs" => {
                        self.switch(c, right, cy, s.while_game, Act::WhileGame);
                        let k = self.mo.on("whilegame", self.state == crate::app::WAITS, 36.0);
                        c.group(k, 0.0, 1.0, r(x, ry, w, ROW), || c.text("No game now", r(x + 210.0, ry - 0.5, right - 56.0 - x - 210.0, ROW), 13.0, false, Al::R, SUB));
                    }
                    "4:3 games" => {
                        self.seg(c, right, cy, &[(0, "Black bars"), (1, "Stretch to fill")], s.stretch as u32, &Act::Stretch);
                        // The icon shows the choice: the game in the clip, with bars or as wide as the clip.
                        let k = self.mo.on("stretch", s.stretch, 36.0);
                        let b = r(x + 19.0, ry + ROW / 2.0 - 5.5, 15.0, 11.0);
                        c.ring(b, 2.5, TEXT, 1.2);
                        let gw = 5.0 + 6.0 * k;
                        c.fill(r(b.x + (b.w - gw) / 2.0, b.y + 2.0, gw, b.h - 4.0), 1.0, TEXT);
                        c.group(k, 0.0, 1.0, r(x, ry, w, ROW), || c.text("Only in full screen", r(x + 120.0, ry - 0.5, right - 202.0 - x - 120.0, ROW), 13.0, false, Al::R, SUB));
                    }
                    "Replay" => self.seg(c, right, cy, &[(0, "In RAM"), (1, "On the disk")], s.disk as u32, &Act::Disk),
                    "Date" => {
                        let l: Vec<(u32, &str)> = settings::DATES.iter().enumerate().map(|(i, t)| (i as u32, *t)).collect();
                        self.seg_in(c, right, cy, &l, s.date, &Act::Date, w - 110.0);
                    }
                    "A folder for each game" => self.switch(c, right, cy, s.folders, Act::Folders),
                    "Discord status" => self.switch(c, right, cy, s.discord, Act::Status),
                    "Technical values" => {
                        let bw = c.g.text_width("Open", 13.0, true) + 28.0;
                        self.button(c, r(right - bw, cy, bw, 32.0), None, "Open", Act::Go(Page::Values), false);
                    }
                    "Resolution" => {
                        let v = if s.height == 0 { 0 } else { near(&HEIGHTS[1..], s.height) };
                        self.seg(c, right, cy, &HEIGHTS, v, &Act::Height)
                    }
                    "Used space" => {
                        let t = self.space();
                        c.text(&t, r(x + 150.0, ry - 0.5, right - x - 150.0, ROW), 13.0, false, Al::R, SUB);
                    }
                    "Storage limit" => self.seg(c, right, cy, &tidy::LIMITS, near(&tidy::LIMITS, s.limit_gb), &Act::Limit),
                    "Discord limit" => self.seg(c, right, cy, &crate::share::LIMITS, near(&crate::share::LIMITS, s.discord_mb), &Act::DiscordMb),
                    "Frame rate" => self.seg(c, right, cy, &RATES, near(&RATES, s.fps), &Act::Fps),
                    "Bitrate" => {
                        c.text(&format!("{} Mbit/s", s.bitrate), r(right - 84.0, ry - 0.5, 80.0, ROW), 13.0, true, Al::R, TEXT);
                        let ms = if self.is_down(&Act::Bitrate) { 0.0 } else { 60.0 };
                        self.slider(c, r(right - 310.0, ry + ROW / 2.0 - 2.0, 216.0, 4.0), settings::stop_place(&settings::RATES, s.bitrate), 9.0, Act::Bitrate, ms);
                    }
                    "Format" => {
                        // Only the formats that this PC can make.
                        let can = |i: usize| i == 0 || i == self.format() || self.encoders.as_ref().map_or(true, |l| !l[i].0.is_empty());
                        let l: Vec<(u32, &str)> = crate::codec::ALL.iter().enumerate().filter(|f| can(f.0)).map(|(i, f)| (i as u32, f.1)).collect();
                        self.seg(c, right, cy, &l, self.format() as u32, &Act::Format)
                    }
                    "Encoder" => self.encoder_button(c, r(right - DEVICE_W, cy, DEVICE_W, 32.0)),
                    "Desktop sound" => self.switch(c, right, cy, s.desktop_audio, Act::Desktop),
                    "Microphone" => {
                        self.switch(c, right, cy, s.mic, Act::Mic);
                        // The slider is there while the microphone is on.
                        let k = self.mo.on("micvolume", s.mic, 36.0);
                        if k > 0.0 {
                            let was = std::mem::replace(&mut self.ghost, !s.mic);
                            let ms = if self.is_down(&Act::MicVolume) { 0.0 } else { 60.0 };
                            c.group(k, 0.0, 1.0, r(x, ry, w, ROW), || {
                                c.text(&format!("{} %", s.mic_volume), r(right - 112.0, ry - 0.5, 56.0, ROW), 13.0, true, Al::R, TEXT);
                                self.slider(c, r(right - 270.0, ry + ROW / 2.0 - 2.0, 150.0, 4.0), s.mic_volume as f32 / 200.0, 9.0, Act::MicVolume, ms);
                            });
                            self.ghost = was;
                        }
                    }
                    "Popup" => self.switch(c, right, cy, s.popup, Act::Popup),
                    "Sound" => self.switch(c, right, cy, s.sound, Act::Sound),
                    "Start with Windows" => self.switch(c, right, cy, self.autostart, Act::Autostart),
                    "Look for updates" => self.switch(c, right, cy, s.updates, Act::Updates),
                    "Log" => {
                        self.switch(c, right, cy, s.log, Act::Log);
                        let bw = c.g.text_width("Open folder", 13.0, true) + 28.0;
                        self.button(c, r(right - 56.0 - bw, cy, bw, 32.0), None, "Open folder", Act::LogFolder, false);
                    }
                    "Version" => {
                        use update::State::*;
                        let now = update::VERSION;
                        let (t, name, act) = match &self.update {
                            Unknown => (now.to_string(), "Check", Act::Look),
                            Asking => (now.to_string(), "Checking", Act::Look),
                            Newest => (format!("{now} is the newest"), "Check", Act::Look),
                            Failed => (format!("{now}, no answer from GitHub"), "Check", Act::Look),
                            New(v) => (format!("{v} is ready"), "Update", Act::Update),
                            Loading(v, x) => (format!("{v}, {} %", (x * 100.0) as u32), "Update", Act::Update),
                        };
                        let bw = c.g.text_width(name, 13.0, true) + 28.0;
                        let b = r(right - bw, cy, bw, 32.0);
                        self.button(c, b, None, name, act, false);
                        c.text(&t, r(x + 130.0, ry - 0.5, b.x - 12.0 - x - 130.0, ROW), 13.0, false, Al::R, SUB);
                    }
                    _ => {
                        let bw = c.g.text_width("Change", 13.0, true) + 28.0;
                        let b = r(right - bw, cy, bw, 32.0);
                        self.button(c, b, None, "Change", Act::Browse, false);
                        let short = s.folder.components().rev().take(2).collect::<Vec<_>>();
                        let t = short.iter().rev().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("\\");
                        let tw = (c.g.text_width(&t, 13.0, false) + 20.0).min(w - 330.0);
                        let q = r(b.x - 8.0 - tw, cy, tw, 32.0);
                        let k = self.lit(q, &Act::Folder);
                        c.fill(q, SMALL, wa(HOVER * k));
                        c.text(&t, r(q.x + 8.0, q.y - 0.5, q.w - 12.0, q.h), 13.0, false, Al::R, mix(SUB, WHITE, k));
                    }
                }
            }
            });
            ys[col] = b.bottom() + 24.0;
        }
        self.content = ys[0].max(ys[1]) - top + 24.0;
        self.scroll_bar(c, p, self.content, self.scroll);
    }
}

// ---------------------------------------------------------------- behaviour

impl Ui {
    fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    unsafe fn paint(&mut self) {
        // Nobody sees a minimized window, and it has no room for anything. When it is back, `WM_SIZE` asks for a picture.
        if IsIconic(self.hwnd).as_bool() {
            return;
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(self.hwnd, &mut rc);
        let (pw, ph) = ((rc.right).max(1) as u32, (rc.bottom).max(1) as u32);
        (self.w, self.h) = (pw as f32 / self.scale, ph as f32 / self.scale);
        let s = match self.surf.take() {
            Some(s) => {
                if let Some(h) = &s.hwnd_rt {
                    let now = h.GetPixelSize();
                    if (now.width, now.height) != (pw, ph) {
                        let _ = h.Resize(&windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width: pw, height: ph });
                    }
                }
                s
            }
            None => match Surface::for_window(&self.g, self.hwnd, pw, ph, self.scale * 96.0) {
                Ok(s) => s,
                Err(_) => return,
            },
        };
        let g = &*(&self.g as *const Gfx);
        s.rt.BeginDraw();
        self.draw(&s.canvas(g));
        // After a graphics driver reset, the next paint makes a new surface.
        if s.rt.EndDraw(None, None).is_ok() {
            self.surf = Some(s);
        } else {
            self.redraw();
        }
        if self.mo.busy {
            self.animate();
        }
        if !self.spin_on && self.spins() {
            self.spin_on = true;
            SetTimer(self.hwnd, 3, 33, None);
        }
    }

    fn clamp_scroll(&mut self) {
        let room = (self.content - (self.h - TOP - GAP)).max(0.0);
        self.scroll_to = self.scroll_to.within(0.0, room);
    }

    /// A short message inside the window.
    fn say(&mut self, t: &str) {
        self.note = Some((t.into(), Instant::now(), false));
    }

    /// Something did not work. All errors are red.
    fn fail(&mut self, t: &str) {
        crate::log::note(format!("The window shows: {t}"));
        self.note = Some((t.into(), Instant::now(), true));
    }

    /// The fast timer runs only while something moves.
    unsafe fn animate(&self) {
        if !self.ticking.replace(true) {
            SetTimer(self.hwnd, 2, 15, None);
        }
    }

    unsafe fn step(&mut self) {
        let mut busy = self.mo.busy && !IsIconic(self.hwnd).as_bool();
        let end = self.ends().1;
        let jump = self.player.as_ref().filter(|p| end > 0.0 && p.playing() && !p.seeking()).and_then(|p| self.after_hole(p.pos()));
        if let Some(p) = &mut self.player {
            if p.moving() {
                busy = true;
                if p.playing() && end > 0.0 && p.pos() >= end - 0.02 {
                    p.play(false);
                } else if let Some(t) = jump {
                    // Over a part that goes away, as in the new clip.
                    p.seek(t);
                }
                if p.update() {
                    if let Some(s) = &self.surf {
                        s.forget("video");
                    }
                } else if !self.mo.busy {
                    // No new picture and no movement: nothing to draw.
                    return;
                }
            }
        }
        if !busy {
            let _ = KillTimer(self.hwnd, 2);
            self.ticking.set(false);
        }
        self.redraw();
    }

    unsafe fn go(&mut self, v: View) {
        if v == self.view {
            return;
        }
        self.back.push(self.view.clone());
        self.forward.clear();
        self.show(v);
    }

    unsafe fn show(&mut self, v: View) {
        self.close_field(false);
        let film = |p: Page| matches!(p, Page::Editor | Page::Viewer);
        // From clip to clip in one view: only the picture and the timeline change.
        let same = v.page == self.view.page && film(v.page);
        if self.full.is_some() && !same {
            self.full_screen();
            self.grow = None;
        }
        self.confirm = None;
        if v.page != Page::Library {
            self.picked.clear();
        }
        // The old picture has the menu on it and takes it along.
        (self.menu, self.menu_was) = (None, None);
        self.capture_key = None;
        self.focus = None;
        let order = |p: Page| match p {
            Page::Library | Page::Viewer => 0,
            Page::Editor => 1,
            Page::Settings => 2,
            Page::Values => 3,
        };
        (self.fly, self.land) = (None, None);
        if !same {
            self.keep = true;
            self.view_time = Instant::now();
            self.turn += 1;
            self.side = (order(v.page) - order(self.view.page)) as f32;
            if film(v.page) && v.clip.is_some() {
                if film(self.view.page) && v.clip == self.view.clip {
                    self.fly = Some(self.video_at);
                    self.side = 0.0;
                } else if self.view.page == Page::Library {
                    // From the card that the user opened.
                    let zero = TOP - self.scroll;
                    let card = self.shown.iter().find(|s| Some(&s.0.path) == v.clip.as_ref()).map(|s| s.1);
                    self.fly = card.map(|b| r(b.x, zero + b.y, b.w, b.h));
                    if self.fly.is_some() {
                        self.side = 0.0;
                    }
                }
            }
            if self.view.page == Page::Viewer && v.page == Page::Library {
                self.land = self.view.clip.clone().map(|p| (p, self.video_at));
            }
        }
        self.pick_find |= v.page == Page::Editor && self.view.page != Page::Editor;

        // The picture on the screen stays until the new clip has one. The same clip goes on at the same place.
        let old = self.player.take();
        let mut from = None;
        self.last_pic = if film(self.view.page) && film(v.page) {
            if v.clip == self.view.clip {
                from = old.as_ref().map(|p| p.pos());
            }
            old.and_then(|mut p| p.frame.take()).or_else(|| self.last_pic.take())
        } else {
            drop(old);
            v.clip.as_ref().and_then(|p| self.imgs.get(p)).cloned()
        };
        self.open_nr += 1;
        (self.pieces, self.steps, self.fade, self.look) = (vec![], vec![], None, (0.0, 1.0));
        self.gain = 1.0;
        self.parts = [(1.0, true); PARTS];
        self.drag_pos = None;
        self.jumped = Instant::now();
        if self.view.page == Page::Library && !same {
            self.lib_scroll = (self.scroll_to, self.content);
        }
        (self.scroll, self.scroll_to, self.content) = (0.0, 0.0, 0.0);
        if v.page == Page::Library && film(self.view.page) {
            (self.scroll_to, self.content) = self.lib_scroll;
            self.scroll = self.scroll_to;
        }
        if !same || v.page != Page::Editor {
            (self.strip, self.wave, self.wave_was) = (vec![(None, None, Instant::now()); STRIP], vec![], vec![]);
            (self.has, self.one) = (vec![], 0.0);
        }
        if let Some(s) = &self.surf {
            s.forget("video");
            s.forget("last");
        }
        self.wanted.fetch_add(1, Ordering::Relaxed);
        if let (true, Some(p)) = (film(v.page), &v.clip) {
            self.player = Some(Player::open(p, self.hwnd, WM_PLAYER));
            if let Some(q) = &self.player {
                q.volume(self.s.volume);
                if let Some(t) = from {
                    q.seek(t);
                }
            }
            if v.page == Page::Editor {
                self.last_edit = Some(p.clone());
                let _ = self.strips.send(Job::Strip(p.clone(), self.wanted.load(Ordering::Relaxed)));
            }
        }
        self.view = v;
        if self.view.page == Page::Settings {
            self.look_at_devices();
        }
        if matches!(self.view.page, Page::Settings | Page::Values) {
            self.ask_values();
        }
        self.go_on = false;
        self.animate();
    }

    /// The window without borders over the whole screen, and back.
    /// Only the size changes, in one step. The view, the player and all places stay as they are.
    unsafe fn full_screen(&mut self) {
        let corner = |h: HWND| {
            let mut p = POINT::default();
            let _ = ClientToScreen(h, &mut p);
            (p.x as f32, p.y as f32)
        };
        let (from, was) = (self.video_at, corner(self.hwnd));
        // Windows must not add its own movement.
        let quick = |on: bool| {
            let v = BOOL(on as i32);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &v as *const _ as *const _, 4);
        };
        let how = SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOCOPYBITS;
        quick(true);
        self.calm = true;
        frame_line(self.hwnd, self.full.is_some());
        if let Some((old, q, style)) = self.full.take() {
            SetWindowLongW(self.hwnd, GWL_STYLE, style);
            if old.showCmd == SW_SHOWMAXIMIZED.0 as u32 {
                let _ = SetWindowPlacement(self.hwnd, &old);
            }
            let _ = SetWindowPos(self.hwnd, None, q.left, q.top, q.right - q.left, q.bottom - q.top, how | SWP_NOZORDER);
        } else {
            let mut old = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let mut m = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let mut now = RECT::default();
            if GetWindowPlacement(self.hwnd, &mut old).is_err() || GetWindowRect(self.hwnd, &mut now).is_err() || !GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut m).as_bool() {
                frame_line(self.hwnd, true);
                return quick(false);
            }
            let style = GetWindowLongW(self.hwnd, GWL_STYLE);
            self.full = Some((old, now, style));
            self.moved = Instant::now();
            SetWindowLongW(self.hwnd, GWL_STYLE, style & !((WS_OVERLAPPEDWINDOW | WS_MAXIMIZE).0 as i32));
            let q = m.rcMonitor;
            let _ = SetWindowPos(self.hwnd, HWND_TOP, q.left, q.top, q.right - q.left, q.bottom - q.top, how);
        }
        quick(false);
        let now = corner(self.hwnd);
        self.grow = Some((r(from.x + (was.0 - now.0) / self.scale, from.y + (was.1 - now.1) / self.scale, from.w, from.h), Instant::now()));
        // The new picture comes at once. Else Windows shows the old one in the wrong size.
        self.redraw();
        let _ = UpdateWindow(self.hwnd);
    }

    /// The clip before or after this one, in the order of the library.
    unsafe fn neighbour(&mut self, d: isize) {
        let list = self.found();
        let Some(i) = list.iter().position(|c| Some(&c.path) == self.view.clip.as_ref()) else { return };
        if let Some(c) = list.get((i as isize + d) as usize) {
            // Not in the history: Esc goes back to the library.
            let on = self.playing();
            self.show(View { page: self.view.page, clip: Some(c.path.clone()) });
            self.go_on = on;
        }
    }

    /// Read the favorites, if that did not work before. False: they are not known, so nothing may replace or ignore them.
    fn read_favs(&mut self) -> bool {
        if self.favs_unread {
            match settings::read_text(&Settings::favorites_path()) {
                Ok(t) => self.favs.extend(t.lines().map(PathBuf::from)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return false,
            }
            self.favs_unread = false;
        }
        true
    }

    /// Change the favorites. The window shows only what is in the file: the storage limit reads the file.
    fn set_favs(&mut self, f: &mut dyn FnMut(&mut HashSet<PathBuf>)) -> bool {
        if !self.read_favs() {
            self.fail("Favorites cannot be read");
            return false;
        }
        let mut new = self.favs.clone();
        f(&mut new);
        if new == self.favs {
            return true;
        }
        let mut v: Vec<String> = new.iter().map(|p| p.display().to_string()).collect();
        order::sort(&mut v, |a, b| a < b);
        if settings::write_whole(&Settings::favorites_path(), &v.join("\r\n")).is_err() {
            self.fail("Favorite not saved");
            return false;
        }
        self.favs = new;
        true
    }

    /// The player loaded something or finished a seek.
    unsafe fn player_event(&mut self) {
        let Some(p) = &mut self.player else { return };
        if p.broken() {
            self.player = None;
            return self.fail("Windows cannot play this file");
        }
        if !p.ready() {
            return;
        }
        if self.pieces.is_empty() {
            self.piece_nr += 1;
            self.pieces = vec![Part { id: self.piece_nr, a: 0.0, b: p.len() }];
            p.gain(self.gain);
            if p.silent() {
                self.note = Some(("Windows gives no sound now. The clip plays without sound".into(), Instant::now(), true));
            }
            // An opened clip waits for the user. Only the next or previous one goes on when the last one played.
            if self.go_on {
                p.play(true);
            }
        }
        if !p.playing() && p.update() {
            if let Some(s) = &self.surf {
                s.forget("video");
            }
        }
        if p.moving() {
            self.animate();
        }
        self.redraw();
    }

    /// Does a thread write a file that the user asked for?
    fn busy(&self) -> bool {
        self.saving || self.sharing.is_some()
    }

    unsafe fn worker_results(&mut self) {
        // `show`: it worked, but there is something that the user must know.
        let (mut failed, mut show) = (false, false);
        while let Ok(d) = self.done.try_recv() {
            match d {
                Done::Thumb(p, img, len) => {
                    if let Some(c) = self.clips.iter_mut().find(|c| c.path == p) {
                        c.len = len;
                    }
                    if let Some(i) = img {
                        if let Some(s) = &self.surf {
                            s.forget(&p.display().to_string());
                        }
                        self.img_at.insert(p.clone(), Instant::now());
                        self.imgs.insert(p, i);
                    }
                }
                Done::Strip(p, i, img) => {
                    if self.view.clip.as_ref() == Some(&p) && i < self.strip.len() {
                        let e = &mut self.strip[i];
                        *e = (e.1.take().or(e.0.take()), Some(img), Instant::now());
                        if let Some(s) = &self.surf {
                            s.forget(&format!("strip{i}"));
                            s.forget(&format!("strip{i}o"));
                        }
                    }
                }
                Done::Devices(d) => self.devices = Some(d),
                Done::Encoders(l) => self.encoders = Some(l),
                // While a version comes, an older question has no meaning.
                Done::Update(u) => {
                    if !matches!((&self.update, &u), (update::State::Loading(..), n) if !matches!(n, update::State::Loading(..))) {
                        self.update = u;
                    }
                }
                Done::Installed(true) => self.restart = true,
                Done::Installed(false) => {
                    if let Some(v) = self.update.version() {
                        self.update = update::State::New(v.to_string());
                    }
                    self.fail("Not updated");
                }
                Done::Parts(p, v) => {
                    if self.view.clip.as_ref() == Some(&p) {
                        (self.has, self.one) = v;
                    }
                }
                Done::Step(x) => {
                    if let Some(s) = &mut self.sharing {
                        s.1 = x;
                    }
                }
                Done::Shared(old, new) => {
                    self.sharing = None;
                    // Tests do not touch the clipboard of the user.
                    let lost = new.as_ref().map_or(false, |x| x.1);
                    let ok = new.map_or(false, |(p, _)| cfg!(test) || media::data_object(&p).and_then(|d| OleSetClipboard(&d)).and_then(|_| OleFlushClipboard()).is_ok());
                    if ok {
                        // The icon in the editor shows it. Everywhere else a message does.
                        if lost {
                            show = true;
                            self.say("Copied without sound: Windows cannot read the sound of this clip");
                        } else if self.view.page != Page::Editor || self.view.clip.as_ref() != Some(&old) || self.full.is_some() {
                            self.say("Copied for Discord");
                        }
                        self.shared = Some((old, Instant::now()));
                    } else {
                        failed = true;
                        self.fail("Not copied");
                    }
                }
                Done::Levels(p, v) => {
                    if self.view.clip.as_ref() == Some(&p) {
                        self.wave_was = std::mem::replace(&mut self.wave, v);
                        self.wave_nr += 1;
                    }
                }
                Done::Cut(old, new, over) => {
                    self.saving = false;
                    let here = self.view.page == Page::Editor && self.view.clip.as_ref() == Some(&old);
                    match new {
                        Some(p) => {
                            if here {
                                self.cut_off();
                            }
                            let mut starred = true;
                            if over {
                                // The same name, but another content.
                                self.imgs.remove(&old);
                                self.asked.remove(&old);
                                if self.favs.contains(&old) && old != p {
                                    starred = self.set_favs(&mut |f| {
                                        f.remove(&old);
                                        f.insert(p.clone());
                                    });
                                }
                            }
                            self.rescan();
                            // Without H.264 the start cannot be clean. Someone who gives the clip away must know it.
                            if crate::cut::hides(&p) {
                                show = true;
                                self.say("Saved, but some removed pictures stay hidden in the file");
                            } else if starred {
                                self.say(if over { "Clip overwritten" } else { "Saved as a new clip" });
                            }
                            if here {
                                self.show(View { page: Page::Editor, clip: Some(p) });
                            }
                        }
                        None => {
                            // The changes stay, so the user can try again.
                            if here && self.player.is_none() {
                                let (gain, parts) = (self.gain, self.parts);
                                let (pieces, steps) = (std::mem::take(&mut self.pieces), std::mem::take(&mut self.steps));
                                self.show(View { page: Page::Editor, clip: Some(old) });
                                (self.pieces, self.gain, self.parts, self.steps) = (pieces, gain, parts, steps);
                                self.set_gain(gain);
                                self.tell_parts();
                            }
                            failed = true;
                            self.fail("Not saved");
                        }
                    }
                }
            }
        }
        if self.closing && (failed || show) {
            // The user must see that.
            let _ = ShowWindow(self.hwnd, SW_SHOW);
        } else if self.closing && !self.busy() {
            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        self.new_version();
        self.redraw();
    }

    /// The new version starts, but not in the middle of a clip or a recording that the user began after the click.
    unsafe fn new_version(&self) {
        if self.restart && !self.busy() && self.asked_save.is_none() && self.film.is_none() {
            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn rescan(&mut self) {
        self.take_clips(media::scan(&self.s.folder));
    }

    /// The result of a scan. Clips that were there before keep what the window knows about them.
    fn take_clips(&mut self, mut v: Vec<Clip>) {
        for c in keep_known(&mut v, &self.clips) {
            self.asked.remove(&c.path);
            c.game = games::of(&c.path, &self.s.folder);
        }
        self.clips = v;
    }

    /// While a recording goes on: one picture for each second, exactly when the time in the button changes.
    unsafe fn next_second(&self) {
        if let Some(ms) = self.film_now() {
            SetTimer(self.hwnd, 5, 1005 - ms % 1000, None);
        } else {
            let _ = KillTimer(self.hwnd, 5);
        }
    }

    unsafe fn refresh(&mut self) {
        let state = tray_window().map_or(0, |t| SendMessageW(t, WM_APP_STATUS, WPARAM(0), LPARAM(0)).0);
        // What the button must also tell.
        let ask = |n: usize| tray_window().map_or(0, |t| SendMessageW(t, WM_APP_INFO, WPARAM(n), LPARAM(0)).0);
        let mut values = false;
        if matches!(self.view.page, Page::Settings | Page::Values) && IsWindowVisible(self.hwnd).as_bool() && !IsIconic(self.hwnd).as_bool() {
            let was = self.stats.get("screen").cloned();
            self.ask_values();
            values = self.view.page == Page::Values || was.as_ref() != self.stats.get("screen");
        }
        let old = (self.filled.map(|f| f / 1000), self.trouble, self.film.is_some(), self.record_bad);
        (self.filled, self.trouble) = (None, None);
        // 0 = no recording. An older recorder gives that answer too.
        self.film = Some(ask(5)).filter(|f| *f > 0).map(|f| f as u32 - 1);
        self.film_at = Instant::now();
        self.record_bad = ask(6) == 2;
        if state == 2 {
            let ms = ask(1);
            self.filled_at = Instant::now();
            self.filled = (ms > 0).then(|| ms as u32 - 1).filter(|f| *f < self.s.clip_seconds * 1000);
            // Some room more than one clip needs.
            let need = 20_000_000 + ask(3).max(0) as u64 * 1100;
            self.trouble = disk(&self.s.folder, need).or((ask(2) > 1).then_some(Pill::Key));
            self.keys_bad = (ask(2) - 1).max(0) as u32;
        } else {
            self.keys_bad = 0;
        }
        // The count goes on also when another window has the focus: one picture per second, only until the buffer is full.
        let now = (self.filled.map(|f| f / 1000), self.trouble, self.film.is_some(), self.record_bad);
        self.next_second();
        self.new_version();
        let told = old != now;
        let new = media::scan(&self.s.folder);
        let same = new.len() == self.clips.len() && new.iter().zip(&self.clips).all(|(a, b)| a.path == b.path && a.bytes == b.bytes);
        if !same {
            // A new file: the recorder saved a clip.
            if new.first().map_or(false, |c| c.time.elapsed().map_or(true, |t| t.as_secs() < 10) && !self.clips.iter().any(|o| o.path == c.path)) {
                if !self.saved.map_or(false, |s| s.1.elapsed().as_secs() < 4) {
                    (self.asked_save, self.saved) = (None, Some((true, Instant::now())));
                }
            }
            self.take_clips(new);
        }
        if self.asked_save.map_or(false, |t| t.elapsed().as_secs() > 60) {
            (self.asked_save, self.saved) = (None, Some((false, Instant::now())));
        }
        let old_pill = self.saved.map_or(false, |s| s.1.elapsed().as_secs_f32() > 2.0);
        if old_pill {
            self.saved = None;
        }
        // With a button it stays longer, and it does not go away under the mouse.
        let hot = self.can_undo() && self.at(self.mouse.0, self.mouse.1).map_or(false, |h| h.1 == Act::Undo);
        let life = if self.can_undo() { 6.0 } else { 2.5 };
        let old_note = !hot && self.note.as_ref().map_or(false, |n| n.1.elapsed().as_secs_f32() > life);
        if old_note {
            self.note = None;
            // The dust waited for "Undo". Now its memory is free again.
            if self.dust.as_ref().map_or(false, |a| !a.back && a.d.ends()) {
                self.dust = None;
            }
        }
        if state != self.state || !same || old_note || old_pill || told || values || self.saved.is_some() {
            self.state = state;
            self.redraw();
        }
    }

    /// The recorder tells what it does. The numbers are at `WM_APP_EVENT`.
    unsafe fn recorder_event(&mut self, what: usize) {
        match what {
            4 => {
                self.s.told = Settings::load().told;
                self.look_for_update()
            }
            0 | 1 => (self.asked_save, self.saved) = (None, Some((what == 1, Instant::now()))),
            5 => self.say("Recording saved"),
            6 => self.fail("Recording not possible"),
            7 => self.fail("Recording not ready yet, it is safe"),
            2 => (self.asked_save, self.saved) = (Some(Instant::now()), None),
            8 => {
                (self.asked_save, self.saved) = (None, None);
                self.say("No game to clip. \"Only the game\" is on");
            }
            9 => self.say("No game runs. The replay starts with it"),
            _ => {}
        }
        self.refresh();
        self.redraw();
    }

    unsafe fn apply(&mut self, n: Settings) {
        if n == self.s {
            return;
        }
        let moved = n.folder != self.s.folder;
        // A recording must not end because of a setting.
        let later = self.film.is_some() && self.s.restarts(&n);
        let was = std::mem::replace(&mut self.s, n);
        if !was.unread {
            self.kept = was;
        }
        if self.s.save().is_err() {
            // The recorder goes on with the old values, so the window shows them.
            self.s = self.kept.clone();
            if let Some(p) = &self.player {
                p.volume(self.s.volume);
            }
            return self.fail("Settings not saved");
        }
        self.kept = self.s.clone();
        if later {
            self.say("Starts after the recording");
        }
        if moved {
            self.game.clear();
            self.rescan();
        }
        if let Some(t) = tray_window() {
            let _ = PostMessageW(t, WM_APP_RELOAD, WPARAM(0), LPARAM(0));
        }
    }

    /// The place of the video format in `codec::ALL`. Automatic: the same choice as in `encoder::pick`.
    fn format(&self) -> usize {
        crate::codec::choose(self.s.format, self.encoders.as_ref().map_or(true, |l| !l[2].0.is_empty() && l[2].1 && l[2].0.iter().all(|n| crate::codec::good_av1(n)))) as usize
    }

    /// The lists come from a thread: some sound drivers need a moment.
    unsafe fn look_at_devices(&mut self) {
        self.screens = screens::list();
        self.in_thread(|tell| {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            tell(Done::Encoders(crate::encoder::names()));
            tell(Done::Devices([crate::audio::devices(false), crate::audio::devices(true)]))
        });
    }

    /// The screen that is recorded: the chosen one, else the one that the recorder told.
    fn screen_now(&self) -> Option<&screens::Screen> {
        let now = self.stats.get("screen");
        self.screens.iter().find(|s| s.id == self.s.screen).or_else(|| self.screens.iter().find(|s| Some(&s.name) == now)).or_else(|| self.screens.iter().find(|s| (s.at.0, s.at.1) == (0, 0)))
    }

    /// Ask the recorder for its values.
    unsafe fn ask_values(&mut self) {
        ANSWER.lock().unwrap().clear();
        if let Some(t) = tray_window() {
            SendMessageW(t, WM_APP_INFO, WPARAM(4), LPARAM(self.hwnd.0 as isize));
        }
        let new: HashMap<String, String> = ANSWER.lock().unwrap().lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        let was = std::mem::replace(&mut self.stats, new);
        self.stats_at = (std::mem::replace(&mut self.stats_time, Instant::now()), was);
    }

    /// Ask for a folder or for a program file. None: the user stopped.
    unsafe fn choose(&self, folder: bool) -> Option<String> {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = if folder { dialog.SetOptions(FOS_PICKFOLDERS) } else { dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Programs"), pszSpec: w!("*.exe") }]) };
        dialog.Show(self.hwnd).ok()?;
        let p = dialog.GetResult().and_then(|i| i.GetDisplayName(SIGDN_FILESYSPATH)).ok()?;
        let path = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        Some(path)
    }

    unsafe fn browse(&mut self) {
        if let Some(path) = self.choose(true).filter(|p| !p.is_empty()) {
            let mut n = self.s.clone();
            n.folder = path.into();
            self.apply(n);
        }
    }

    /// Ask for the program file of a game, or of a program for `sound`.
    unsafe fn browse_program(&mut self, sound: bool) {
        if let Some(path) = self.choose(false).filter(|p| p.to_lowercase().ends_with(".exe")) {
            let name = games::name_of(&path, &games::known_path());
            self.act(if sound { Act::ProgramAdd(path, name) } else { Act::GameAdd(path, name) });
        }
    }

    /// Open the text field, see `Ink`. All of the text is selected.
    unsafe fn open_field(&mut self, f: Field, text: &str) {
        self.close_field(false);
        let t = wide(text);
        let k = |v: f32| (v * self.scale).round() as i32;
        // Windows shows its list of words for some languages at this field.
        let (x, y) = (k(self.mouse.0.max(0.0)), k(self.mouse.1.max(0.0)));
        let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0080); // ES_AUTOHSCROLL
        let Ok(e) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), PCWSTR(t.as_ptr()), style, x, y, k(200.0), k(20.0), self.hwnd, HMENU(1 as *mut _), None, None) else { return };
        // It has no visible area: the window draws the text.
        SetWindowRgn(e, CreateRectRgn(0, 0, 0, 0), false);
        SendMessageW(e, 0x00c5, WPARAM(if matches!(f, Field::Length(_)) { 8 } else { 200 }), LPARAM(0)); // EM_SETLIMITTEXT
        self.ink = Ink { seconds: self.ink.seconds, ..Default::default() };
        self.field = Some((e, f));
        self.select(0, t.len() as u32 - 1);
        let blink = GetCaretBlinkTime();
        if blink != 0 && blink != u32::MAX {
            SetTimer(self.hwnd, 4, blink, None);
        }
        let _ = SetFocus(e);
        self.redraw();
    }

    /// Select from one letter to another. The caret is at `to`.
    unsafe fn select(&mut self, from: u32, to: u32) {
        let Some((e, _)) = self.field else { return };
        SendMessageW(e, EM_SETSEL, WPARAM(from as usize), LPARAM(to as isize));
        self.read_field();
        self.ink.caret = to.min(self.ink.text.len() as u32);
    }

    /// The letter at the mouse.
    unsafe fn letter(&self) -> u32 {
        self.g.text_hit(&self.ink.text, self.ink.font.0, self.ink.font.1, self.mouse.0 - self.ink.left)
    }

    fn word(&self, p: u32) -> (u32, u32) {
        let t = &self.ink.text;
        let part = |c: &u16| char::from_u32(*c as u32).map_or(true, |c| c.is_alphanumeric());
        let p = (p as usize).min(t.len());
        let a = t[..p].iter().rposition(|c| !part(c)).map_or(0, |i| i + 1);
        let b = t[p..].iter().position(|c| !part(c)).map_or(t.len(), |i| p + i);
        (a as u32, b as u32)
    }

    /// Take the text and the selection from the field of Windows.
    unsafe fn read_field(&mut self) {
        let Some((e, f)) = self.field else { return };
        let text: Vec<u16> = self.field_text(e).encode_utf16().collect();
        let mut s = (0u32, 0u32);
        SendMessageW(e, EM_GETSEL, WPARAM(&mut s.0 as *mut u32 as usize), LPARAM(&mut s.1 as *mut u32 as isize));
        let n = text.len() as u32;
        s = (s.0.min(n), s.1.min(n));
        if text == self.ink.text && s == self.ink.sel {
            return;
        }
        // Windows does not tell which end moves. It is the one that is new.
        self.ink.caret = if s.0 != self.ink.sel.0 && s.1 == self.ink.sel.1 { s.0 } else { s.1 };
        if text != self.ink.text {
            self.ink.caret = s.1;
            if let (Field::Length(_), Some(v)) = (f, settings::parse_length(&String::from_utf16_lossy(&text))) {
                self.ink.seconds = v;
            }
        }
        (self.ink.text, self.ink.sel, self.ink.off) = (text, s, false);
        let blink = GetCaretBlinkTime();
        if blink != 0 && blink != u32::MAX {
            // The caret stays on while the user types.
            SetTimer(self.hwnd, 4, blink, None);
        }
        self.redraw();
    }

    /// The slider or the arrow keys gave a new length.
    unsafe fn set_span(&mut self, v: u32) {
        let Some((e, _)) = self.field else { return };
        if v == self.ink.seconds {
            return;
        }
        let t = wide(&length_short(v));
        let _ = SetWindowTextW(e, PCWSTR(t.as_ptr()));
        self.select(0, t.len() as u32 - 1);
        self.ink.seconds = v;
    }

    unsafe fn field_text(&self, e: HWND) -> String {
        let mut b = [0u16; 260];
        let n = GetWindowTextW(e, &mut b);
        String::from_utf16_lossy(&b[..n as usize])
    }

    unsafe fn close_field(&mut self, keep: bool) {
        let Some((e, f)) = self.field.take() else { return };
        let t = self.field_text(e);
        let _ = KillTimer(self.hwnd, 4);
        let _ = DestroyWindow(e);
        self.ink.from = None;
        match f {
            Field::Search if !keep && self.view.page == Page::Library => {}
            Field::Rename if keep => self.rename(t.trim()),
            // `seconds` is the last length that had a meaning.
            Field::Length(i) if keep => {
                let mut n = self.s.clone();
                n.set_length(i, self.ink.seconds);
                self.apply(n);
            }
            Field::Game(i) if keep && !t.trim().is_empty() => {
                let mut n = self.s.clone();
                if let Some(g) = n.games.get_mut(i) {
                    g.1 = t.trim().to_string();
                }
                self.apply(n);
            }
            Field::Text => {
                // `s.name` changed with each letter. Compare with the file.
                let mut n = Settings::load();
                let now = std::mem::replace(&mut self.s, n.clone());
                if keep && !now.name.is_empty() {
                    n.name = now.name;
                }
                self.apply(n);
            }
            _ => {}
        }
        self.redraw();
    }

    unsafe fn rename(&mut self, name: &str) {
        let Some(old) = self.view.clip.clone() else { return };
        let clean: String = name.chars().filter(|c| !"\\/:*?\"<>|".contains(*c) && !c.is_control()).collect();
        let clean = clean.trim_end_matches(['.', ' ']);
        let ext = old.extension().map_or("mp4".into(), |e| e.to_string_lossy().into_owned());
        let new = old.with_file_name(format!("{clean}.{ext}"));
        if clean.is_empty() || new == old {
            return;
        }
        // The clip can be a favorite, and the list needs its new name.
        if !self.read_favs() {
            return self.fail("Favorites cannot be read");
        }
        // The player holds the file open.
        self.player.take().map(Player::close);
        // Another case of the letters is the same file.
        if new.exists() && new.to_string_lossy().to_lowercase() != old.to_string_lossy().to_lowercase() {
            self.fail("Name is in use");
        } else if self.favs.contains(&old) && !self.set_favs(&mut |f| _ = f.insert(new.clone())) {
            // Without the star the storage limit could delete it.
        } else if std::fs::rename(&old, &new).is_ok() {
            if let Some(i) = self.imgs.remove(&old) {
                self.imgs.insert(new.clone(), i);
            }
            for v in self.back.iter_mut().chain(self.forward.iter_mut()) {
                if v.clip.as_ref() == Some(&old) {
                    v.clip = Some(new.clone());
                }
            }
            self.favs.contains(&old).then(|| self.set_favs(&mut |f| _ = f.remove(&old)));
            self.rescan();
            self.show(View { page: self.view.page, clip: Some(new) });
            return;
        } else {
            self.favs.contains(&old).then(|| self.set_favs(&mut |f| _ = f.remove(&new)));
            self.fail("Not renamed");
        }
        self.show(View { page: self.view.page, clip: Some(old) });
    }

    /// Move clips to the recycle bin. The user already said yes.
    unsafe fn delete(&mut self, list: Vec<PathBuf>) {
        let film = matches!(self.view.page, Page::Editor | Page::Viewer);
        // In the editor the next clip opens.
        let order = self.sorted(self.clips.clone());
        let at = order.iter().position(|c| Some(&c.path) == self.view.clip.as_ref());
        let mut pics = self.pictures(&list);
        let was = if film { order.clone() } else { self.found() };
        let (view, pos) = (self.view.clone(), self.player.as_ref().map_or(0.0, |p| p.pos()));
        self.player.take().map(Player::close);
        // A clip that does not fit in the recycle bin needs one more question. For the storage limit it stays.
        let (files, stay) = media::recycle(&list, self.forever.is_none());
        let gone: Vec<&PathBuf> = list.iter().filter(|p| !p.exists()).collect();
        for way in [&mut self.back, &mut self.forward] {
            way.retain(|v| v.clip.as_ref().map_or(true, |p| !gone.contains(&p)));
        }
        let favs: Vec<PathBuf> = self.favs.iter().filter(|p| gone.contains(p)).cloned().collect();
        if !favs.is_empty() {
            self.set_favs(&mut |f| f.retain(|p| !gone.contains(&p)));
        }
        self.picked.clear();
        self.rescan();
        if film {
            let open = self.view.clip.clone().filter(|p| !gone.contains(&p));
            if open.is_some() {
                self.show(View { page: self.view.page, clip: open });
            } else if self.view.page == Page::Editor {
                let next = order[at.unwrap_or(0)..].iter().chain(order.iter().rev()).map(|c| c.path.clone()).find(|p| !gone.contains(&p));
                self.show(View { page: Page::Editor, clip: next });
            } else {
                self.show(View { page: Page::Library, clip: None });
            }
        }
        pics.retain(|p| gone.contains(&&p.0));
        self.to_dust(pics, &was);
        // After the second question, those from the first one can still come back.
        let before = self.undo.take().filter(|_| self.forever.is_some());
        let n = before.as_ref().map_or(0, |u| u.files.len());
        let mut u = before.unwrap_or(Undo { files: vec![], favs: vec![], view, pos, then: self.view.clone() });
        u.files.extend(files);
        u.favs.extend(favs);
        u.then = self.view.clone();
        self.undo = Some(u).filter(|u| !u.files.is_empty());
        if !stay.is_empty() && self.limit_ask.is_none() {
            (self.confirm, self.forever, self.focus) = (Some(stay), Some(Instant::now()), Some(Act::No));
        } else if gone.len() < list.len() {
            self.fail("Not deleted");
        } else if n > 0 {
            self.say(&format!("{} clips deleted, {} for ever", n + list.len(), list.len()));
        } else if list.len() == 1 {
            self.say("Clip deleted");
        } else {
            self.say(&format!("{} clips deleted", list.len()));
        }
    }

    /// Select a clip, or take it out. With Shift: all clips from the last one to this one.
    fn pick(&mut self, p: PathBuf, range: bool) {
        let list = self.found();
        let at = |p: &PathBuf| list.iter().position(|c| c.path == *p);
        match (range, self.pick_from.as_ref().and_then(at), at(&p)) {
            (true, Some(a), Some(b)) => self.picked.extend(list[a.min(b)..=a.max(b)].iter().map(|c| c.path.clone())),
            _ => {
                if !self.picked.remove(&p) {
                    self.picked.insert(p.clone());
                }
            }
        }
        self.pick_from = Some(p);
    }

    unsafe fn set_gain(&mut self, g: f32) {
        // It holds a little at 100 %.
        let g = (g.within(0.0, 2.0) * 100.0).round() / 100.0;
        self.gain = if (g - 1.0).abs() < 0.035 { 1.0 } else { g };
        if let Some(p) = &self.player {
            p.gain(self.gain);
        }
    }

    /// The answer comes from a thread. The window does not wait.
    fn look_for_update(&mut self) {
        if self.update.version().is_some() || self.update == update::State::Asking {
            return;
        }
        self.update = update::State::Asking;
        self.in_thread(|tell| tell(Done::Update(update::look())));
    }

    fn in_thread(&self, f: impl FnOnce(&dyn Fn(Done)) + Send + 'static) {
        let (done, h) = (self.tell.clone(), self.hwnd.0 as isize);
        crate::go(move || {
            f(&|d| {
                let _ = done.send(d);
                unsafe {
                    let _ = PostMessageW(HWND(h as *mut _), WM_WORKER, WPARAM(0), LPARAM(0));
                }
            })
        });
    }

    unsafe fn act(&mut self, a: Act) {
        // The menu with the sounds stays open: the user can change more than one.
        if !matches!(a, Act::PartOff(_) | Act::PartLevel(_)) {
            self.menu = None;
        }
        if a != Act::Yes {
            self.confirm = None;
        }
        let mut n = self.s.clone();
        match a {
            Act::Min => drop(ShowWindow(self.hwnd, SW_MINIMIZE)),
            Act::Max => drop(ShowWindow(self.hwnd, if IsZoomed(self.hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE })),
            Act::Close => drop(PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0))),
            Act::Back => {
                if let Some(v) = self.back.pop() {
                    self.forward.push(self.view.clone());
                    self.show(v);
                }
            }
            Act::Forward => {
                if let Some(v) = self.forward.pop() {
                    self.back.push(self.view.clone());
                    self.show(v);
                }
            }
            Act::Go(Page::Editor) => {
                if self.view.page != Page::Editor {
                    // From the viewer: the same clip. Else the newest one.
                    // From the library or the settings: the clip that was open here last, else the newest one.
                    let last = self.last_edit.clone().filter(|p| self.clips.iter().any(|c| c.path == *p));
                    let clip = self.view.clip.clone().or(last).or_else(|| self.clips.first().map(|c| c.path.clone()));
                    self.go(View { page: Page::Editor, clip });
                }
            }
            Act::Go(page) => self.go(View { page, clip: None }),
            // Nothing can be saved now: to the setting that can change it.
            Act::Save if matches!(self.pill(), Pill::DiskFull | Pill::NoFolder) => {
                self.go(View { page: Page::Settings, clip: None });
                self.focus = Some(Act::Browse);
            }
            Act::Save if self.pill() == Pill::NoGame => {
                self.go(View { page: Page::Settings, clip: None });
                self.focus = Some(Act::WhileGame);
            }
            Act::FixKey => {
                self.go(View { page: Page::Settings, clip: None });
                self.focus = Some(Act::Hotkey(self.bad_key().unwrap_or(0)));
            }
            Act::Save => match tray_window() {
                Some(t) if self.state == 4 => drop(PostMessageW(t, WM_APP_PAUSE, WPARAM(0), LPARAM(0))),
                Some(t) => {
                    self.asked_save = Some(Instant::now());
                    let _ = PostMessageW(t, WM_APP_SAVE, WPARAM(0), LPARAM(0));
                }
                None => open_window(&[]),
            },
            Act::Record => {
                if let Some(t) = tray_window() {
                    let _ = PostMessageW(t, crate::app::WM_APP_COMMAND, WPARAM(crate::app::CMD_RECORD), LPARAM(0));
                }
            }
            Act::RecordKeyGone => {
                self.capture_key = None;
                n.record_vk = 0;
            }
            Act::Pause => {
                if let Some(t) = tray_window() {
                    let _ = PostMessageW(t, WM_APP_PAUSE, WPARAM(0), LPARAM(0));
                }
            }
            Act::Search => {
                let q = self.query.clone();
                self.open_field(Field::Search, &q);
            }
            Act::ClearSearch => {
                self.close_field(false);
                self.query.clear();
                self.game.clear();
            }
            Act::Game(k) => {
                self.game = k;
                self.scroll_to = 0.0;
            }
            Act::Column => n.column = !n.column,
            Act::Preset(v) => {
                if let Some(q) = settings::PRESETS.iter().find(|q| q.0 == v) {
                    (n.height, n.fps, n.bitrate) = (q.2, q.3, settings::good_rate(q.2, q.3, q.4));
                }
            }
            Act::Part(3) => {
                let (own, on) = settings::name_parts(&n.name);
                if own.is_empty() {
                    self.s.name = settings::name_pattern("OpenClip", on);
                    return self.open_field(Field::Text, "OpenClip");
                }
                // One part must stay.
                if on.contains(&true) {
                    n.name = settings::name_pattern("", on);
                }
            }
            Act::Part(v) => {
                let (own, mut on) = settings::name_parts(&n.name);
                on[v as usize] ^= true;
                let new = settings::name_pattern(&own, on);
                if !new.is_empty() {
                    n.name = new;
                }
            }
            Act::NameText => {
                let own = settings::name_parts(&n.name).0;
                // The caret goes to the letter under the mouse.
                let text: Vec<u16> = own.encode_utf16().collect();
                let left = self.hits.iter().find(|h| h.1 == Act::NameText).map_or(0.0, |h| h.0.x + 11.0);
                let p = self.g.text_hit(&text, 13.0, false, self.mouse.0 - left);
                self.open_field(Field::Text, &own);
                if self.mouse.0 > left - 11.0 {
                    self.select(p, p);
                }
                return;
            }
            Act::Pick(p) => self.pick(p, false),
            Act::PickAll => self.picked = self.found().into_iter().map(|c| c.path).collect(),
            Act::PickNone => self.picked.clear(),
            Act::DeletePicked => {
                let l: Vec<PathBuf> = self.clips.iter().map(|c| c.path.clone()).filter(|p| self.picked.contains(p)).collect();
                if !l.is_empty() {
                    (self.confirm, self.limit_ask, self.forever) = (Some(l), None, None);
                }
            }
            Act::Delete(p) if self.picked.contains(&p) => return self.act(Act::DeletePicked),
            Act::Delete(p) => {
                if let Some(q) = &self.player {
                    q.play(false);
                }
                (self.confirm, self.limit_ask, self.forever) = (Some(vec![p]), None, None);
            }
            // The second click of a double click is no answer.
            Act::Yes if self.forever.map_or(false, |t| t.elapsed().as_millis() < 600) => {}
            Act::Yes => {
                if let Some(l) = self.confirm.take() {
                    if let Some(v) = self.limit_ask {
                        n.limit_gb = v;
                    }
                    self.delete(l);
                }
            }
            // The others are gone already, and "Undo" brings them back.
            Act::No if self.forever.is_some() => {
                if let Some(n) = self.undo.as_ref().map(|u| u.files.len()) {
                    self.say(&if n == 1 { "Clip deleted".into() } else { format!("{n} clips deleted") });
                }
            }
            Act::No => {}
            Act::Undo => self.undo(),
            Act::GainReset => self.set_gain(1.0),
            Act::Open(p) => self.go(View { page: Page::Viewer, clip: Some(p) }),
            // From clip to clip in the editor is not a step in the history.
            Act::Edit(p) if self.view.page == Page::Editor => {
                self.snip = None;
                if self.view.clip.as_ref() != Some(&p) {
                    self.show(View { page: Page::Editor, clip: Some(p) });
                }
            }
            Act::Edit(p) => self.go(View { page: Page::Editor, clip: Some(p) }),
            Act::Rename(p) => {
                if self.view.clip.as_ref() != Some(&p) {
                    self.go(View { page: Page::Viewer, clip: Some(p.clone()) });
                }
                let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.open_field(Field::Rename, &name);
            }
            Act::Menu(p) => self.menu = Some((self.mouse.0 - 8.0, self.mouse.1 + 8.0, Menu::Clip(p))),
            Act::SortMenu => self.menu = Some((self.filter_at.right() - 248.0, BAR - 2.0, Menu::Sort)),
            Act::Sort(v) => {
                n.sort = v;
                self.scroll_to = 0.0;
            }
            Act::FavOnly => {
                self.fav_only = !self.fav_only;
                self.scroll_to = 0.0;
            }
            Act::Fav(p) => {
                self.set_favs(&mut |f| {
                    if !f.remove(&p) {
                        f.insert(p.clone());
                    }
                });
            }
            Act::Prev => self.neighbour(-1),
            Act::Next => self.neighbour(1),
            Act::Full => {
                // The clip goes on as it was: it plays, or it waits.
                self.full_screen();
            }
            Act::Mute => {
                if n.volume > 0 {
                    self.loud = n.volume;
                    n.volume = 0;
                } else {
                    n.volume = self.loud;
                }
                if let Some(p) = &self.player {
                    p.volume(n.volume);
                }
            }
            Act::Copy(p) => {
                let ok = media::data_object(&p).and_then(|d| OleSetClipboard(&d)).and_then(|_| OleFlushClipboard()).is_ok();
                if ok {
                    self.say("Copied");
                } else {
                    self.fail("Not copied");
                }
            }
            Act::Discord(p) => {
                if self.sharing.is_none() {
                    let here = self.view.page == Page::Editor && self.view.clip.as_ref() == Some(&p);
                    let parts = if here { self.parts_to_save() } else { vec![(0.0, 1e9)] };
                    let how = if here { self.sound() } else { Sound::SAME };
                    // The clips of a new folder have no length yet. Then the worker finds out.
                    let len = if here { self.length() } else { self.clips.iter().find(|c| c.path == p).and_then(|c| c.len).unwrap_or(0.0) };
                    if !crate::share::fits(parts.iter().map(|p| p.1.min(len) - p.0).sum(), self.s.discord_mb) {
                        return self.fail("Too long for Discord");
                    }
                    if !here {
                        self.say("Copying for Discord");
                    }
                    self.shared = None;
                    self.sharing = Some((p.clone(), 0.0));
                    let _ = self.jobs.send(Job::Share(p, parts, how, self.s.discord_mb));
                }
            }
            Act::DiscordMb(v) => n.discord_mb = v,
            Act::Limit(v) if v == n.limit_gb => {}
            Act::Limit(v) if v > 0 && !self.read_favs() => self.fail("Favorites cannot be read"),
            Act::Limit(v) => {
                let l = tidy::list(&self.clips, v, &|p| self.favs.contains(p));
                if l.is_empty() {
                    n.limit_gb = v;
                    if v > 0 {
                        self.say("The oldest clips make room, favorites stay");
                    }
                } else {
                    // Nothing goes away without a question.
                    (self.confirm, self.limit_ask, self.forever) = (Some(l), Some(v), None);
                }
            }
            Act::Show(p) => media::show_in_folder(&p),
            Act::Play => {
                let cut = self.ends();
                let jump = self.player.as_ref().and_then(|p| self.after_hole(p.pos()));
                if let Some(p) = &self.player {
                    if p.playing() {
                        p.play(false);
                    } else {
                        if p.pos() >= cut.1 - 0.05 || p.pos() < cut.0 {
                            self.jumped = Instant::now();
                            p.seek(cut.0);
                        } else if let Some(t) = jump {
                            self.jumped = Instant::now();
                            p.seek(t);
                        }
                        p.play(true);
                        self.animate();
                    }
                }
            }
            Act::SoundMenu => {
                let b = self.sound_at;
                self.menu = Some((b.x - 7.0, b.y - 6.0, Menu::Parts));
                if let (n @ 1.., Some(p)) = (self.has.len(), &self.player) {
                    p.load_parts(n);
                }
            }
            Act::PartOff(PARTS) => self.set_gain(if self.gain > 0.0 { 0.0 } else { 1.0 }),
            Act::PartOff(i) => {
                let p = &mut self.parts[i];
                *p = if p.0 == 0.0 { (1.0, true) } else { (p.0, !p.1) };
                self.tell_parts();
            }
            Act::Split => {
                if let (true, Some(i)) = (self.can_split(), self.piece_here()) {
                    let pos = self.position().0;
                    self.remember();
                    let new = self.piece(pos, self.pieces[i].b);
                    self.pieces[i].b = pos;
                    self.pieces.insert(i + 1, new);
                }
            }
            Act::PartGone => {
                if let (false, Some(i)) = (self.saving, self.piece_here()) {
                    if self.pieces.len() < 2 {
                        self.say("One part must stay");
                    } else {
                        self.remember();
                        let p = self.pieces.remove(i);
                        self.fade = Some((p.a, p.b, true, Instant::now()));
                    }
                }
            }
            Act::PartBack => {
                if let (false, Some((a, b, i))) = (self.saving, self.gap_here()) {
                    self.remember();
                    let new = self.piece(a, b);
                    self.pieces.insert(i, new);
                    self.fade = Some((a, b, false, Instant::now()));
                }
            }
            Act::StepBack => {
                // A click on an end is a step too, but it changed nothing.
                while !self.saving && self.down.is_none() {
                    match self.steps.pop() {
                        Some(s) if s == self.pieces => {}
                        Some(s) => {
                            self.pieces = s;
                            break;
                        }
                        None => return self.act(Act::Undo),
                    }
                }
            }
            Act::SaveMenu => {
                let b = self.save_at;
                self.menu = Some((b.right() - 228.0, b.y - 84.0, Menu::Save));
            }
            // The new file can have another ending, and then the star goes with it.
            Act::SaveCut(true) if !self.read_favs() => self.fail("Favorites cannot be read"),
            Act::SaveCut(over) => {
                if let (true, false, Some(p)) = (self.is_changed(), self.saving, self.view.clip.clone()) {
                    self.saving = true;
                    let parts = self.parts_to_save();
                    // The dust needs the whole timeline.
                    self.look = (0.0, 1.0);
                    if over {
                        // The player holds the file open. Its picture stays.
                        if let Some(q) = self.player.take() {
                            self.last_pic = q.frame.clone().or(self.last_pic.take());
                            q.close();
                            if let Some(s) = &self.surf {
                                s.forget("last");
                            }
                        }
                    }
                    let _ = self.jobs.send(Job::Cut(p, parts, self.sound(), over));
                }
            }
            Act::Length(i, 0) => {
                let now = n.keys().get(i).map_or(30, |k| k.seconds);
                self.ink.seconds = now;
                let now = length_short(now);
                return self.open_field(Field::Length(i), &now);
            }
            Act::Length(i, v) => n.set_length(i, v),
            Act::KeyAdd => {
                self.capture_key = None;
                n.more.extend(n.next_key());
            }
            Act::KeyGone(i) => {
                let mut k = n.keys();
                if k.len() > 1 && i < k.len() {
                    k.remove(i);
                    self.key_ids.remove(i);
                    self.capture_key = None;
                    n.set_keys(k);
                }
            }
            Act::GameMenu => {
                self.programs = games::programs(&n.games);
                let b = self.games_at;
                self.menu = Some((b.x + 12.0, b.bottom() - 4.0, Menu::Games));
            }
            Act::GameFile => return self.browse_program(false),
            Act::GameAdd(exe, name) => match n.games.iter().any(|g| g.0.eq_ignore_ascii_case(&exe)) {
                true => self.say("This game is in the list"),
                false => n.games.push((exe, name)),
            },
            Act::GameName(i) => {
                let name = n.games.get(i).map_or(String::new(), |g| g.1.clone());
                return self.open_field(Field::Game(i), &name);
            }
            Act::GameGone(i) => {
                if i < n.games.len() {
                    n.games.remove(i);
                }
            }
            Act::ByHand(v) => n.by_hand = v == 1,
            Act::ProgramMenu => {
                self.programs = games::with_sound(&n.programs);
                let b = self.programs_at;
                self.menu = Some((b.x + 12.0, b.bottom() - 4.0, Menu::Programs));
            }
            Act::ProgramFile => return self.browse_program(true),
            Act::ProgramAdd(exe, name) => {
                // Only the name of the file counts, see `Settings::wish`.
                let file = |p: &str| p.rsplit('\\').next().unwrap_or("").to_lowercase();
                if n.programs.iter().any(|g| file(&g.0) == file(&exe)) {
                    self.say("This program is in the list");
                } else if n.programs.len() < crate::audio::PROGRAMS {
                    n.programs.push((exe, name));
                }
            }
            Act::ProgramGone(i) => {
                if i < n.programs.len() {
                    n.programs.remove(i);
                }
            }
            Act::Fps(v) => n.fps = v,
            Act::Height(v) => n.height = v,
            Act::Desktop => n.desktop_audio = !n.desktop_audio,
            Act::Mic => n.mic = !n.mic,
            Act::Screen(id) => n.screen = id,
            Act::ScreenAuto => {
                // From automatic to the screen that is recorded now.
                n.screen = if n.screen.is_empty() { self.screen_now().map_or(String::new(), |s| s.id.clone()) } else { String::new() };
            }
            Act::OnlyGame => n.only_game = !n.only_game,
            Act::WhileGame => n.while_game = !n.while_game,
            Act::DeviceMenu(mic) => {
                self.look_at_devices();
                let b = self.device_at[mic as usize];
                self.menu = Some((b.right() - DEVICE_W, b.bottom() + 4.0, Menu::Devices(mic)));
            }
            Act::EncoderMenu => {
                let b = self.encoder_at;
                self.menu = Some((b.right() - DEVICE_W, b.bottom() + 4.0, Menu::Encoders));
            }
            Act::Encoder(name) => n.encoder = name,
            // Each format has its own encoders.
            Act::Format(v) => {
                if v != self.format() as u32 {
                    n.encoder = String::new();
                }
                n.format = v;
            }
            Act::Extension => {
                let t = wide(&format!("ms-windows-store://search/?query={}%20Video%20Extension", crate::codec::Format::of(self.format() as u32).name()));
                ShellExecuteW(self.hwnd, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
            }
            Act::Device(true, id) => n.mic_device = id,
            Act::Device(false, id) => n.sound_device = id,
            Act::Disk(v) => n.disk = v == 1,
            Act::Stretch(v) => n.stretch = v == 1,
            Act::Corner(v) => n.corner = v,
            Act::Date(v) => n.date = v,
            Act::Folders => n.folders = !n.folders,
            Act::Status => n.discord = !n.discord,
            Act::Popup => n.popup = !n.popup,
            Act::Sound => n.sound = !n.sound,
            Act::Updates => n.updates = !n.updates,
            Act::Log => {
                n.log = !n.log;
                crate::log::set(n.log);
            }
            Act::LogFolder => {
                // Before the first line there is no file. The settings are in the same folder.
                let p = crate::log::path();
                media::show_in_folder(&if p.exists() { p } else { Settings::path() });
            }
            Act::Look => self.look_for_update(),
            Act::Update => {
                // The program starts again after an update. That must not end a clip in the middle.
                if self.film.is_some() {
                    self.say("Stop the recording first");
                } else if self.saving || self.sharing.is_some() || self.asked_save.is_some() {
                    self.say("Wait for the clip first");
                } else if let update::State::New(v) = self.update.clone() {
                    self.update = update::State::Loading(v.clone(), 0.0);
                    self.in_thread(move |tell| {
                        let last = Cell::new(0.0f32);
                        let ok = update::install(&v, &|x| {
                            if x - last.get() > 0.02 || x == 1.0 {
                                last.set(x);
                                tell(Done::Update(update::State::Loading(v.clone(), x)));
                            }
                        });
                        tell(Done::Installed(ok));
                    });
                }
            }
            Act::Autostart => {
                set_autostart(!self.autostart);
                self.autostart = autostart_is_on();
            }
            Act::Hotkey(i) => self.capture_key = (self.capture_key != Some(i)).then_some(i),
            Act::Browse => return self.browse(),
            Act::Folder => {
                let _ = std::fs::create_dir_all(&self.s.folder);
                let t = crate::app::wide_path(&self.s.folder);
                ShellExecuteW(self.hwnd, w!("open"), PCWSTR(t.as_ptr()), None, None, SW_SHOWNORMAL);
            }
            Act::Nothing | Act::CloseMenu | Act::Span(_) | Act::Bitrate | Act::MicVolume | Act::Volume | Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) | Act::Pan | Act::Gain | Act::PartLevel(_) => {}
        }
        self.apply(n);
        self.redraw();
    }

    fn at(&self, x: f32, y: f32) -> Option<(R, Act)> {
        let h = self.hits.iter().rev().find(|h| h.0.has(x, y)).cloned()?;
        // The level line lies on the timeline.
        if h.1 == Act::Seek && self.view.page == Page::Editor && self.wave.len() > 1 && self.menu.is_none() && self.confirm.is_none() {
            let t = self.wave_box;
            let i = (self.time_at(t, x) / self.length().max(0.001) * (self.wave.len() - 1) as f64).round().max(0.0) as usize;
            let near = i.saturating_sub(1)..=(i + 1).min(self.wave.len() - 1);
            // Steep parts of the line: take the whole height of the step.
            let ys = near.map(|i| wave_place(t, self.gain, self.wave[i]));
            let (lo, hi) = ys.fold((f32::MAX, f32::MIN), |a, y| (a.0.min(y), a.1.max(y)));
            if y > lo - 6.0 && y < hi + 6.0 {
                return Some((h.0, Act::Gain));
            }
        }
        Some(h)
    }

    unsafe fn drag(&mut self) {
        let Some((a, b, ..)) = self.down.clone() else { return };
        let (x, y) = self.mouse;
        // The place on a slider.
        let part = ((x - b.x - 9.0) / (b.w - 18.0)).within(0.0, 1.0);
        match a {
            Act::Bitrate => {
                // Written to the file when the mouse button goes up.
                let s = settings::RATES;
                self.s.bitrate = s[(part * (s.len() - 1) as f32).round() as usize];
            }
            Act::Span(i) if self.field.map_or(false, |f| f.1 == Field::Length(i)) => {
                let s = settings::stops();
                let v = s[(part * (s.len() - 1) as f32).round() as usize];
                self.set_span(v);
            }
            Act::MicVolume => {
                let v = part * 200.0;
                // 100 % is easy to hit.
                self.s.mic_volume = if (v - 100.0).abs() < 4.0 { 100 } else { v.round() as u32 };
            }
            Act::Volume => {
                self.s.volume = (part * 100.0).round() as u32;
                if let Some(p) = &self.player {
                    p.volume(self.s.volume);
                }
            }
            Act::PartLevel(i) => self.set_part(i, part),
            Act::Gain => {
                let t = self.wave_box;
                // A click is no pull, see `WM_LBUTTONUP`.
                if (self.gain_from.1 - y).abs() < 3.0 && self.gain == self.gain_from.0 {
                    return;
                }
                self.set_gain(self.gain_from.0 + (self.gain_from.1 - y) / ((t.h - 12.0) * 0.5));
            }
            Act::Pan => {
                let (t, w) = (self.wave_box, self.look.1 - self.look.0);
                self.pan(self.pan_from + ((x - self.down.as_ref().unwrap().2) / t.w) as f64, w);
            }
            Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) => {
                let Some(t) = self.hits.iter().find(|h| h.1 == Act::Seek).map(|h| h.0) else { return };
                let len = self.length();
                let s = if let Some((i, end)) = self.end_of(&a) {
                    let mut s = self.time_at(t, x + self.grab.0);
                    // It holds on to the place where the playhead was.
                    if (s - self.grab.1).abs() < 6.0 * len * (self.seen.1 - self.seen.0) / t.w as f64 {
                        s = self.grab.1;
                    }
                    // Up to the next part, and never shorter than `LEAST`.
                    let p = self.pieces[i];
                    let least = (p.b - p.a).min(LEAST);
                    if end {
                        let most = self.pieces.get(i + 1).map_or(len, |n| n.a);
                        self.pieces[i].b = s.max(p.a + least).min(most);
                        self.pieces[i].b - 0.02
                    } else {
                        let first = if i > 0 { self.pieces[i - 1].b } else { 0.0 };
                        self.pieces[i].a = s.min(p.b - least).max(first);
                        self.pieces[i].a
                    }
                } else {
                    self.time_at(t, x)
                };
                self.drag_pos = Some(s);
                self.jumped = Instant::now();
                if let Some(p) = &self.player {
                    if self.view.page == Page::Editor {
                        p.play(false);
                    }
                    p.seek(s);
                    self.animate();
                }
            }
            // A clip can be dragged into Discord, a folder or another program. In this window nothing moves.
            Act::Open(p) if x < 0.0 || y < 0.0 || x >= self.w || y >= self.h => {
                self.down = None;
                let _ = ReleaseCapture();
                media::carry(&p);
            }
            _ => {}
        }
    }

    unsafe fn key(&mut self, vk: u32) {
        let held = |k: VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
        let (ctrl, alt, shift) = (held(VK_CONTROL), held(VK_MENU), held(VK_SHIFT));
        let k = VIRTUAL_KEY(vk as u16);
        if let Some(i) = self.capture_key {
            if [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN].contains(&k) {
                return;
            }
            self.capture_key = None;
            if k != VK_ESCAPE {
                let mut n = self.s.clone();
                let mods = alt as u32 | (ctrl as u32) << 1 | (shift as u32) << 2;
                let used = |k: settings::Key| (k.vk, k.mods) == (vk, mods);
                // One key cannot do both things.
                if i == RECORD_KEY && n.keys().into_iter().any(used) {
                    self.fail("This key saves clips");
                } else if i != RECORD_KEY && n.record().map_or(false, used) {
                    self.fail("This key is for recordings");
                } else if i == RECORD_KEY {
                    (n.record_vk, n.record_mods) = (vk, mods);
                    self.apply(n);
                } else {
                    n.set_key(i, vk, mods);
                    self.apply(n);
                }
            }
            return self.redraw();
        }
        let editor = self.view.page == Page::Editor;
        let viewer = self.view.page == Page::Viewer;
        let library = self.view.page == Page::Library;
        if self.confirm.is_some() {
            match k {
                VK_ESCAPE => self.act(Act::No),
                // A click takes the focus away. "For ever" needs it on the button.
                VK_RETURN if self.focus == Some(Act::Yes) || self.focus != Some(Act::No) && self.forever.is_none() => self.act(Act::Yes),
                VK_RETURN => self.act(Act::No),
                VK_TAB | VK_LEFT | VK_RIGHT => self.focus = Some(if self.focus == Some(Act::No) { Act::Yes } else { Act::No }),
                _ => {}
            }
            return self.redraw();
        }
        // Each line of a menu has its key.
        if let Some((_, _, m)) = self.menu.clone() {
            let name = if k == VK_DELETE { "D".to_string() } else { ((vk as u8) as char).to_string() };
            if m != Menu::Sort && !ctrl {
                let a = self.lines(&m).1.into_iter().find_map(|l| match l {
                    Line::Item(_, _, a, _, key) if key == name => Some(a),
                    _ => None,
                });
                if let Some(a) = a {
                    return self.act(a);
                }
            }
        }
        match k {
            // The arrows go through an open menu, and Tab through all that has no other key.
            VK_UP | VK_DOWN | VK_TAB if k == VK_TAB || self.menu.is_some() => {
                let tab = k == VK_TAB;
                let skip = |a: &Act| matches!(a, Act::Nothing | Act::CloseMenu) || tab && matches!(a, Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) | Act::Pan);
                let list: Vec<Act> = self.hits.iter().map(|h| h.1.clone()).filter(|a| !skip(a)).collect();
                let (n, back) = (list.len().max(1), if tab { shift } else { k == VK_UP });
                let i = match self.focus.as_ref().and_then(|f| list.iter().position(|a| a == f)) {
                    None => if back && !tab { n - 1 } else { 0 },
                    Some(i) => (i + if back { n - 1 } else { 1 }) % n,
                };
                if !tab || !list.is_empty() {
                    self.focus = list.get(i).cloned();
                }
            }
            VK_RETURN => {
                if let Some(a) = self.focus.clone() {
                    self.act(a);
                }
            }
            VK_SPACE => match self.focus.clone() {
                Some(a) => self.act(a),
                None if editor || viewer => self.act(Act::Play),
                None => {}
            },
            VK_ESCAPE => {
                if self.menu.take().is_none() && self.focus.take().is_none() {
                    if self.full.is_some() {
                        self.act(Act::Full);
                    } else if !self.picked.is_empty() {
                        self.picked.clear();
                    } else if editor || viewer || self.view.page == Page::Values {
                        self.act(Act::Back);
                    }
                }
            }
            VK_LEFT | VK_RIGHT if matches!(self.focus, Some(Act::PartLevel(_))) => {
                let Some(Act::PartLevel(i)) = self.focus else { return };
                let now = if i < PARTS { self.parts[i].0 } else { self.gain / 2.0 };
                self.set_part(i, now + if k == VK_LEFT { -0.05 } else { 0.05 });
            }
            VK_LEFT if alt => self.act(Act::Back),
            VK_RIGHT if alt => self.act(Act::Forward),
            VK_LEFT | VK_RIGHT if self.focus == Some(Act::Bitrate) => {
                let mut n = self.s.clone();
                let next = if k == VK_LEFT { settings::RATES.iter().rev().find(|v| **v < n.bitrate) } else { settings::RATES.iter().find(|v| **v > n.bitrate) };
                n.bitrate = next.copied().unwrap_or(n.bitrate);
                self.apply(n);
            }
            VK_LEFT | VK_RIGHT if self.focus == Some(Act::MicVolume) => {
                let mut n = self.s.clone();
                n.mic_volume = if k == VK_LEFT { n.mic_volume.saturating_sub(5) } else { (n.mic_volume + 5).min(200) };
                self.apply(n);
            }
            VK_LEFT | VK_RIGHT if editor && shift => self.next_picture(k == VK_RIGHT),
            VK_LEFT | VK_RIGHT if editor || viewer => {
                if let Some(p) = &self.player {
                    self.jumped = Instant::now();
                    let d = if editor { 1.0 } else { 5.0 };
                    p.seek((p.pos() + if k == VK_LEFT { -d } else { d }).min(p.len()));
                    self.animate();
                }
            }
            VK_UP | VK_DOWN if editor && self.wave.len() > 1 => self.set_gain(self.gain + if k == VK_UP { 0.05 } else { -0.05 }),
            VK_S if editor && !ctrl => self.act(Act::Split),
            VK_S if editor && ctrl && self.is_changed() => self.act(Act::SaveMenu),
            VK_A if library && ctrl => self.act(Act::PickAll),
            VK_DELETE if library => self.act(Act::DeletePicked),
            VK_UP if viewer => self.act(Act::Prev),
            VK_DOWN if viewer => self.act(Act::Next),
            VK_F if (viewer || editor) && !ctrl => self.act(Act::Full),
            VK_E if viewer => {
                if let Some(p) = self.view.clip.clone() {
                    self.act(Act::Edit(p));
                }
            }
            VK_B if editor && !ctrl => self.act(Act::Column),
            VK_M if viewer => self.act(Act::Mute),
            // After a change of the timeline, this key never takes the whole clip.
            VK_DELETE if editor && !self.steps.is_empty() => self.act(Act::PartGone),
            VK_DELETE if editor || viewer => {
                if let Some(p) = self.view.clip.clone() {
                    self.act(Act::Delete(p));
                }
            }
            VK_F if ctrl && self.view.page == Page::Library => self.act(Act::Search),
            VK_Z if ctrl && editor && !self.steps.is_empty() => self.act(Act::StepBack),
            VK_Z if ctrl => self.act(Act::Undo),
            VK_1 if ctrl => self.act(Act::Go(Page::Library)),
            VK_2 if ctrl => self.act(Act::Go(Page::Editor)),
            VK_3 if ctrl => self.act(Act::Go(Page::Settings)),
            VK_PRIOR | VK_NEXT => {
                let d = self.h - TOP - 80.0;
                self.scroll_to += if k == VK_PRIOR { -d } else { d };
                self.clamp_scroll();
                self.animate();
            }
            _ => {}
        }
        self.redraw();
    }

}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as i16 as i32, (lp.0 >> 16 & 0xffff) as i16 as i32)
}

/// The line that Windows 11 draws around a window, in the colour of our own line. False: this Windows has no such line.
unsafe fn frame_line(hwnd: HWND, on: bool) -> bool {
    // The colour is grey, so the order of red and blue does not matter. The other number means "no line".
    let v = if on { mix(FRAME, WHITE, LINE).0 } else { 0xffff_fffe };
    DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &v as *const _ as *const _, 4).is_ok()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if UI.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let ui = &mut *UI;
    let scale = ui.scale;
    match msg {
        WM_NCCALCSIZE if wp.0 == 1 => {
            // The whole window is ours, so Windows draws no line around it. `WM_NCHITTEST` makes the edges.
            if ui.full.is_none() && IsZoomed(hwnd).as_bool() {
                // A maximized window is larger than the screen by its edges.
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let d = GetDpiForWindow(hwnd);
                let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, d);
                let (x, y) = (GetSystemMetricsForDpi(SM_CXSIZEFRAME, d) + pad, GetSystemMetricsForDpi(SM_CYSIZEFRAME, d) + pad);
                let q = &mut p.rgrc[0];
                (q.left, q.top, q.right, q.bottom) = (q.left + x, q.top + y, q.right - x, q.bottom - y);
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let d = DefWindowProcW(hwnd, msg, wp, lp);
            if d.0 != HTCLIENT as isize {
                return d;
            }
            let (sx, sy) = xy(lp);
            let mut p = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut p);
            let (x, y) = (p.x as f32 / scale, p.y as f32 / scale);
            let fixed = ui.full.is_some() || IsZoomed(hwnd).as_bool();
            // The edges to change the size, with larger corners.
            const E: f32 = 6.0;
            let edge = !fixed && (x < E || y < E - 1.0 || x >= ui.w - E || y >= ui.h - E);
            let (l, t, rt, b) = (x < 2.0 * E, y < 2.0 * E, x >= ui.w - 2.0 * E, y >= ui.h - 2.0 * E);
            let area = if edge {
                match (l, t, rt, b) {
                    (true, true, ..) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, _, true, true) => HTBOTTOMRIGHT,
                    (true, ..) => HTLEFT,
                    (_, true, ..) => HTTOP,
                    (_, _, true, _) => HTRIGHT,
                    _ => HTBOTTOM,
                }
            } else if ui.full.is_some() {
                HTCLIENT
            } else if y < BAR && ui.menu.is_none() && ui.confirm.is_none() && ui.at(x, y).is_none() {
                HTCAPTION
            } else {
                HTCLIENT
            };
            return LRESULT(area as isize);
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(lp.0 as *mut MINMAXINFO);
            // A small screen can be smaller than that.
            let q = work_area();
            m.ptMinTrackSize = POINT { x: ((MIN.0 * scale).ceil() as i32).min(q.right - q.left), y: ((MIN.1 * scale).ceil() as i32).min(q.bottom - q.top) };
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            ui.paint();
            let _ = ValidateRect(hwnd, None);
        }
        WM_SIZE => {
            ui.redraw();
        }
        WM_DPICHANGED => {
            ui.scale = (wp.0 & 0xffff) as f32 / 96.0;
            ui.surf = None;
            let q = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(hwnd, None, q.left, q.top, q.right - q.left, q.bottom - q.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            let old = ui.at(ui.mouse.0, ui.mouse.1);
            ui.mouse = (x as f32 / scale, y as f32 / scale);
            ui.moved = Instant::now();
            let mut e = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut e);
            if let Some(p) = ui.ink.from.filter(|_| ui.field.is_some()) {
                let to = ui.letter();
                ui.select(p, to);
            } else if ui.down.is_some() {
                ui.drag();
                ui.redraw();
            } else if old != ui.at(ui.mouse.0, ui.mouse.1) {
                ui.redraw();
            }
        }
        WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT => {
            // The arrows show in which direction a thing can move.
            let a = ui.down.as_ref().map(|d| d.0.clone()).or_else(|| ui.at(ui.mouse.0, ui.mouse.1).map(|h| h.1));
            let id = match a {
                Some(Act::Gain) => IDC_SIZENS,
                Some(Act::TrimA | Act::TrimB | Act::End(..)) => IDC_SIZEWE,
                _ => IDC_ARROW,
            };
            let over = ui.field.is_some() && ui.ink.at.has(ui.mouse.0, ui.mouse.1);
            let id = if ui.ink.from.is_some() || over || matches!(ui.at(ui.mouse.0, ui.mouse.1), Some((_, Act::NameText | Act::GameName(_) | Act::Search))) { IDC_IBEAM } else { id };
            SetCursor(LoadCursorW(None, id).unwrap_or_default());
            return LRESULT(1);
        }
        // The balls in the save button turn only in the active window.
        WM_ACTIVATE => {
            ui.redraw();
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_APP_EVENT => ui.recorder_event(wp.0),
        WM_DISPLAYCHANGE => {
            ui.screens = screens::list();
            ui.redraw();
        }
        WM_MOUSELEAVE => {
            if ui.menu.is_none() {
                ui.mouse = (-1.0, -1.0);
                ui.redraw();
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = xy(lp);
            ui.mouse = (x as f32 / scale, y as f32 / scale);
            let hit = ui.at(ui.mouse.0, ui.mouse.1);
            if let Some((e, f)) = ui.field {
                // A click in the open field puts the caret there, two clicks take the word.
                if ui.ink.at.has(ui.mouse.0, ui.mouse.1) && !matches!(hit, Some((_, Act::ClearSearch))) {
                    let p = ui.letter();
                    if msg == WM_LBUTTONDBLCLK {
                        let (a, b) = ui.word(p);
                        ui.select(a, b);
                    } else {
                        let a = if wp.0 & 0x0004 != 0 { if ui.ink.caret == ui.ink.sel.0 { ui.ink.sel.1 } else { ui.ink.sel.0 } } else { p };
                        ui.ink.from = Some(a);
                        ui.select(a, p);
                        SetCapture(hwnd);
                    }
                    let _ = SetFocus(e);
                    return LRESULT(0);
                }
                // The slider belongs to the field.
                if !matches!((&hit, f), (Some((_, Act::Span(i))), Field::Length(n)) if *i == n) {
                    ui.close_field(true);
                    let _ = SetFocus(hwnd);
                }
            } else {
                let _ = SetFocus(hwnd);
            }
            ui.focus = None;
            if ui.capture_key.is_some() && hit.as_ref().map_or(true, |h| !matches!(h.1, Act::Hotkey(_))) {
                ui.capture_key = None;
            }
            if let Some((b, a)) = hit {
                if a == Act::Gain && msg == WM_LBUTTONDBLCLK {
                    ui.set_gain(1.0);
                    ui.redraw();
                    return LRESULT(0);
                }
                ui.gain_from = (ui.gain, ui.mouse.1);
                if let Some((i, end)) = ui.end_of(&a) {
                    ui.remember();
                    let (p, t, (lo, hi)) = (ui.pieces[i], ui.wave_box, ui.seen);
                    let x = t.x + t.w * (((if end { p.b } else { p.a }) / ui.length().max(0.001) - lo) / (hi - lo)) as f32;
                    ui.grab = (x - ui.mouse.0, ui.position().0);
                }
                if a == Act::Pan {
                    // Beside the light part of the line: it comes to the mouse.
                    let (t, (lo, hi)) = (ui.wave_box, ui.look);
                    let f = ((ui.mouse.0 - t.x) / t.w) as f64;
                    if f < lo || f > hi {
                        ui.pan(f - (hi - lo) / 2.0, hi - lo);
                    }
                    ui.pan_from = ui.look.0;
                }
                ui.down = Some((a, b, ui.mouse.0, ui.mouse.1));
                SetCapture(hwnd);
                if matches!(ui.down.as_ref().unwrap().0, Act::Span(_) | Act::Bitrate | Act::MicVolume | Act::Volume | Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) | Act::PartLevel(_)) {
                    ui.drag();
                }
            }
            ui.redraw();
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            ui.ink.from = None;
            if let Some((a, b, ..)) = ui.down.take() {
                let (x, y) = ui.mouse;
                match a {
                    Act::Bitrate | Act::MicVolume | Act::Volume => {
                        // `drag` changed the value in place. Compare with the file, write and tell the recorder.
                        let n = ui.s.clone();
                        ui.s = Settings::load();
                        ui.apply(n);
                    }
                    Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) => ui.drag_pos = None,
                    // A click on the line of the loudness means the place below it.
                    Act::Gain if ui.gain == ui.gain_from.0 && b.has(x, y) => {
                        let s = ui.time_at(ui.wave_box, x);
                        if let Some(p) = &ui.player {
                            ui.jumped = Instant::now();
                            p.seek(s);
                            ui.animate();
                        }
                    }
                    Act::Pan | Act::Gain | Act::PartLevel(_) | Act::Span(_) => {}
                    // Ctrl and Shift start a selection. After that, a click is enough.
                    Act::Open(p) if b.has(x, y) && ui.menu.is_none() && (wp.0 & 0x000c != 0 || !ui.picked.is_empty()) => ui.pick(p, wp.0 & 0x0004 != 0),
                    a if b.has(x, y) => ui.act(a),
                    _ => {}
                }
            }
            ui.redraw();
        }
        WM_RBUTTONUP => {
            let (x, y) = xy(lp);
            ui.mouse = (x as f32 / scale, y as f32 / scale);
            ui.menu = None;
            let hit = ui.at(ui.mouse.0, ui.mouse.1);
            if let Some((_, Act::Save)) = hit {
                if [2, 4].contains(&ui.state) {
                    let b = ui.pill_box.0;
                    ui.menu = Some((b.x - 7.0, BAR - 2.0, Menu::Pill));
                }
                ui.redraw();
                return LRESULT(0);
            }
            let clip = match hit {
                Some((_, Act::Open(p) | Act::Menu(p) | Act::Fav(p) | Act::Edit(p))) => Some(p),
                Some((_, Act::Play)) if ui.view.page == Page::Viewer => ui.view.clip.clone(),
                _ => None,
            };
            if let Some(p) = clip {
                ui.menu = Some((ui.mouse.0, ui.mouse.1, Menu::Clip(p)));
            }
            ui.redraw();
        }
        // A mouse button as a key for clips. Its "button up" must not go back in the views.
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONDBLCLK if ui.capture_key.is_some() => {
            ui.key_mouse = true;
            ui.key(if matches!(msg, WM_MBUTTONDOWN | WM_MBUTTONDBLCLK) { 4 } else { 4 + (wp.0 >> 16 & 0xffff) as u32 });
        }
        WM_MBUTTONUP => ui.key_mouse = false,
        WM_XBUTTONUP if std::mem::take(&mut ui.key_mouse) || ui.s.keys().iter().chain(&ui.s.record()).any(|k| k.vk == 4 + (wp.0 >> 16 & 0xffff) as u32) => {}
        WM_XBUTTONUP => ui.act(if wp.0 >> 16 & 0xffff == 1 { Act::Back } else { Act::Forward }),
        WM_MOUSEWHEEL => {
            ui.menu = None;
            let d = (wp.0 >> 16) as u16 as i16 as f32 * 0.9;
            if ui.view.page == Page::Editor && ui.wave_box.grow(14.0).has(ui.mouse.0, ui.mouse.1) {
                // The wheel makes the timeline larger, with Shift it goes along.
                let d = d as f64 / 108.0;
                if wp.0 & 0x0004 != 0 {
                    let w = ui.look.1 - ui.look.0;
                    ui.pan(ui.look.0 - d * w * 0.15, w);
                } else {
                    ui.zoom(ui.mouse.0, 0.8f64.powf(d));
                }
            } else if ui.view.page == Page::Editor {
                ui.pick_to -= d;
            } else {
                ui.scroll_to -= d;
                ui.clamp_scroll();
            }
            ui.redraw();
        }
        WM_MOUSEHWHEEL if ui.view.page == Page::Editor => {
            let w = ui.look.1 - ui.look.0;
            ui.pan(ui.look.0 + (wp.0 >> 16) as u16 as i16 as f64 / 120.0 * w * 0.15, w);
            ui.redraw();
        }
        WM_KEYDOWN => ui.key(wp.0 as u32),
        WM_SYSKEYDOWN if ui.capture_key.is_some() || [VK_LEFT.0, VK_RIGHT.0].contains(&(wp.0 as u16)) => ui.key(wp.0 as u32),
        WM_COMMAND => {
            // 0x300 = the text changed, 0x200 = the field lost the focus
            if let Some((e, f)) = ui.field {
                ui.read_field();
                match wp.0 >> 16 {
                    0x300 if f == Field::Text => {
                        let on = settings::name_parts(&ui.s.name).1;
                        ui.s.name = settings::name_pattern(&ui.field_text(e), on);
                        ui.redraw();
                    }
                    0x300 if f == Field::Search => {
                        ui.query = ui.field_text(e);
                        ui.scroll_to = 0.0;
                        ui.redraw();
                    }
                    0x200 => ui.close_field(true),
                    _ => {}
                }
            }
        }
        WM_TIMER if wp.0 == 4 => {
            ui.ink.off = !ui.ink.off;
            ui.redraw();
        }
        WM_TIMER if wp.0 == 2 => ui.step(),
        WM_TIMER if wp.0 == 3 => ui.spin_step(),
        WM_TIMER if wp.0 == 5 => {
            ui.redraw();
            ui.next_second();
        }
        WM_TIMER => ui.refresh(),
        WM_PLAYER => ui.player_event(),
        WM_WORKER => ui.worker_results(),
        // The technical values. Only from the recorder.
        WM_COPYDATA => {
            let d = &*(lp.0 as *const windows::Win32::System::DataExchange::COPYDATASTRUCT);
            if d.dwData == crate::app::DATA_STATS && d.cbData < 100_000 && !d.lpData.is_null() && tray_window().map_or(false, |t| t.0 as usize == wp.0) {
                let t = std::slice::from_raw_parts(d.lpData as *const u8, d.cbData as usize);
                *ANSWER.lock().unwrap() = String::from_utf8_lossy(t).into_owned();
            }
        }
        WM_CLOSE if ui.busy() => {
            ui.closing = true;
            if let Some(p) = &ui.player {
                p.play(false);
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        // The user opened the window again.
        WM_SHOWWINDOW if wp.0 == 1 => {
            ui.closing = false;
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_DESTROY => {
            ui.player = None;
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

/// The screen without the taskbar.
unsafe fn work_area() -> RECT {
    let mut q = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
    let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut q as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    q
}

unsafe fn start_media() {
    let _ = OleInitialize(None);
    let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
}

/// `updated` = the first start after an update.
pub fn run(updated: bool) {
    unsafe {
        // Only one window. A second start shows the first one.
        if let Some(old) = FindWindowW(UI_CLASS, None).ok().filter(|h| !h.is_invalid()) {
            if IsIconic(old).as_bool() {
                let _ = ShowWindow(old, SW_RESTORE);
            }
            if !IsWindowVisible(old).as_bool() {
                let _ = ShowWindow(old, SW_SHOW);
            }
            let _ = SetForegroundWindow(old);
            return;
        }
        update::clean(true);
        let Some(hwnd) = create() else { return };
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if updated {
            (*UI).say(&format!("Updated to {}", update::VERSION));
        }
        if (*UI).s.updates {
            (*UI).look_for_update();
        }

        run_loop(hwnd, None);
        // From here on no file changes its place any more.
        let _files = update::FILES.lock();
        // The user closed the window during a recording: the new version comes with the next start of the program.
        if (*UI).restart && (*UI).film.is_none() {
            update::restart((*UI).state);
        }
    }
}

/// The main loop. `until` is only for tests.
unsafe fn run_loop(hwnd: HWND, until: Option<Instant>) {
        let mut msg = MSG::default();
        let mut last = Instant::now();
        while until.map_or(true, |u| Instant::now() < u) {
            // While something moves: one picture for each picture of the screen. Else the program sleeps.
            if (*UI).mo.busy && !IsIconic(hwnd).as_bool() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        return;
                    }
                    // This loop makes the steps itself. The timer is for the time without this loop, for example while the window moves.
                    if msg.message == WM_TIMER && msg.wParam.0 == 2 {
                        continue;
                    }
                    handle(hwnd, &msg);
                }
                (*UI).step();
                let _ = UpdateWindow(hwnd);
                // 120 pictures per second are enough. A 240 Hz screen would double the work.
                let t = Instant::now();
                next_frame();
                if last.elapsed().as_secs_f32() < 0.006 && t.elapsed().as_secs_f32() < 0.006 {
                    next_frame();
                }
                last = Instant::now();
            } else if GetMessageW(&mut msg, None, 0, 0).as_bool() {
                handle(hwnd, &msg);
            } else {
                return;
            }
        }
}

unsafe fn handle(hwnd: HWND, msg: &MSG) {
    let ui = &mut *UI;
    if let Some((e, f)) = ui.field.filter(|f| f.0 == msg.hwnd) {
        if msg.message == WM_KEYDOWN {
            let key = VIRTUAL_KEY(msg.wParam.0 as u16);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_MENU.0 as i32) >= 0;
            match (key, f) {
                // Enter, Tab and Esc end the text field.
                (VK_RETURN | VK_TAB | VK_ESCAPE, _) => {
                    ui.close_field(key != VK_ESCAPE);
                    let _ = SetFocus(hwnd);
                    return;
                }
                (VK_A, _) if ctrl => return ui.select(0, ui.ink.text.len() as u32),
                // One step longer or shorter.
                (VK_UP | VK_DOWN, Field::Length(_)) => {
                    let (s, now) = (settings::stops(), ui.ink.seconds);
                    let next = if key == VK_UP { s.iter().find(|v| **v > now) } else { s.iter().rev().find(|v| **v < now) };
                    if let Some(v) = next {
                        ui.set_span(*v);
                    }
                    return;
                }
                _ => {}
            }
        }
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
        if ui.field.map_or(false, |f| f.0 == e) {
            ui.read_field();
        }
        return;
    }
    let _ = TranslateMessage(msg);
    DispatchMessageW(msg);
}

/// Make the window. It is not visible yet.
unsafe fn create() -> Option<HWND> {
    start_media();
    let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
    let class = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        lpszClassName: UI_CLASS,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hIcon: load_icon(Mark::App, GetSystemMetrics(SM_CXICON)),
        ..Default::default()
    };
    RegisterClassW(&class);
    let Ok(hwnd) = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        UI_CLASS,
        w!("OpenClip"),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        1080,
        700,
        None,
        None,
        instance,
        None,
    ) else {
        return None;
    };
    let Ok(mut ui) = Ui::new(hwnd, Settings::load()) else { return None };
    ui.scale = GetDpiForWindow(hwnd) as f32 / 96.0;
    let scale = ui.scale;
    UI = Box::into_raw(Box::new(ui));
    (*UI).read_favs();
    let on = BOOL(1);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const _ as *const _, 4);
    // Windows keeps its shadow around the window.
    let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
    (*UI).framed = frame_line(hwnd, true);
    // The new size also makes Windows ask for the frame again (WM_NCCALCSIZE).
    let q = work_area();
    let (sw, sh) = (q.right - q.left, q.bottom - q.top);
    let (w, h) = (((WIN.0 * scale) as i32).min(sw), ((WIN.1 * scale) as i32).min(sh));
    let _ = SetWindowPos(hwnd, None, q.left + (sw - w) / 2, q.top + (sh - h) / 2, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    let ui = &mut *UI;
    ui.refresh();
    SetTimer(hwnd, 1, 1000, None);
    Some(hwnd)
}

// ---------------------------------------------------------------- pictures for review

/// Screens and sound devices for the pictures, not the ones of this PC.
#[cfg(test)]
fn samples(ui: &mut Ui) {
    ui.screens = [(1, 0, "XG27AQ"), (2, -1920, "DELL P2419H"), (3, 2560, "")].iter().map(|(n, x, m)| screens::Screen { name: format!("\\\\.\\DISPLAY{n}"), id: n.to_string(), model: m.to_string(), at: (*x, if *n == 1 { 0 } else { 200 }, if *n == 1 { 2560 } else { 1920 }, if *n == 1 { 1440 } else { 1080 }), hz: 60 }).collect();
    ui.devices = Some([vec![("a".into(), "Speakers (USB Audio)".into()), ("b".into(), "Headphones (Wireless Headset with a long name)".into())], vec![("m".into(), "Microphone (USB Audio)".into())]]);
    let l = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    ui.encoders = Some([(l(&["NVIDIA H.264 Encoder MFT", "Intel\u{ae} Quick Sync Video H.264 Encoder MFT", crate::encoder::PROCESSOR]), true), (l(&["NVIDIA HEVC Encoder MFT"]), false), (l(&["NVIDIA AV1 Encoder MFT"]), true)]);
}

/// Draw each view to a PNG file with the same code as the window. No window opens.
#[cfg(test)]
fn shots(out: &Path, clips: &Path) {
    unsafe {
        start_media();
        let _ = std::fs::create_dir_all(out);
        let s = Settings { folder: clips.to_path_buf(), ..Default::default() };
        let mut ui = Ui::new(HWND::default(), s).expect("ui");
        const K: f32 = 1.5;
        ui.queue.bell.notify_all();
        ui.mo.still = true;
        ui.state = 2;
        ui.autostart = true;
        // The sample clips have no labels.
        for (c, g) in ui.clips.iter_mut().zip(["Rocket League", "Counter-Strike 2", "Counter-Strike 2", "Desktop", "PEAK", "Rocket League", "Rocket League"]) {
            c.game = Some(g.into());
        }
        let snap_at = |ui: &mut Ui, name: &str, w: f32, h: f32, k: f32| {
            (ui.w, ui.h, ui.scale) = (w, h, k);
            let g = &*(&ui.g as *const Gfx);
            let (bmp, s) = g.offscreen((w * k) as u32, (h * k) as u32, k).expect("offscreen");
            // Two passes: the first one asks for thumbnails and finds the places for the mouse.
            for _ in 0..2 {
                s.rt.BeginDraw();
                ui.draw(&s.canvas(g));
                s.rt.EndDraw(None, None).expect("draw");
                let t = Instant::now();
                while ui.imgs.len() < ui.asked.len() && t.elapsed().as_secs() < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    ui.worker_results();
                }
            }
            g.save_png(&bmp, &out.join(name)).expect("png");
        };
        let snap = |ui: &mut Ui, name: &str, w: f32, h: f32| snap_at(ui, name, w, h, K);
        let (w, h) = WIN;
        snap(&mut ui, "01-library.png", w, h);
        for (i, name) in ["close", "max", "min"].iter().enumerate() {
            ui.mouse = (w - 23.0 - 46.0 * i as f32, 20.0);
            for k in [1.0, 1.25, 1.5] {
                snap_at(&mut ui, &format!("01-window-{name}-{}.png", k * 100.0), w, h, k);
            }
        }
        ui.mouse = (-1.0, -1.0);
        let cards: Vec<(R, PathBuf)> = ui.hits.iter().filter_map(|x| if let Act::Open(p) = &x.1 { Some((x.0, p.clone())) } else { None }).collect();
        let Some((card, first)) = cards.get(1).cloned() else {
            println!("no clips in {}", clips.display());
            return;
        };
        ui.mouse = (card.x + 60.0, card.y + 40.0);
        snap(&mut ui, "02-library-hover.png", w, h);
        ui.mouse = (card.right() - 20.0, card.bottom() + 62.0);
        ui.menu = Some((card.right() - 30.0, card.bottom() - 10.0, Menu::Clip(first.clone())));
        snap(&mut ui, "03-library-menu.png", w, h);
        ui.mouse = (700.0, 100.0);
        ui.menu = Some((ui.filter_at.right() - 248.0, BAR - 2.0, Menu::Sort));
        ui.s.sort = 2;
        ui.favs = [cards[1].1.clone(), cards[3].1.clone()].into();
        snap(&mut ui, "04-library-sort.png", w, h);
        ui.s.sort = 0;
        ui.menu = None;
        ui.mouse = (-1.0, -1.0);
        snap(&mut ui, "05-library-small.png", MIN.0, MIN.1);
        ui.picked = cards.iter().skip(1).take(3).map(|c| c.1.clone()).collect();
        snap(&mut ui, "05-library-select.png", w, h);
        ui.confirm = Some(ui.picked.iter().cloned().collect());
        snap(&mut ui, "05-library-delete.png", w, h);
        (ui.confirm, ui.confirm_was) = (None, None);
        ui.picked.clear();

        let load = |ui: &mut Ui| {
            let t = Instant::now();
            while t.elapsed().as_secs() < 10 && ((ui.view.page == Page::Editor && ui.strip.iter().any(|s| s.1.is_none())) || ui.player.as_ref().map_or(true, |p| p.frame.is_none())) {
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                ui.worker_results();
                ui.player_event();
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        };
        // The viewer plays at once. No sound here.
        ui.s.volume = 0;
        ui.go(View { page: Page::Viewer, clip: Some(first.clone()) });
        load(&mut ui);
        if let Some(p) = &ui.player {
            p.play(false);
        }
        ui.s.volume = 80;
        ui.drag_pos = Some(ui.length() * 0.35);
        snap(&mut ui, "06-viewer.png", w, h);
        snap(&mut ui, "06-viewer-small.png", MIN.0, MIN.1);
        ui.full = Some(Default::default());
        snap(&mut ui, "07-viewer-full.png", 1280.0, 720.0);
        ui.full = None;
        ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
        load(&mut ui);
        println!("editor: {} timeline pictures, player picture: {}", ui.strip.iter().filter(|s| s.1.is_some()).count(), ui.player.as_ref().map_or(false, |p| p.frame.is_some()));
        let l = ui.length();
        ui.set_pieces(&[(l * 0.22, l * 0.71)]);
        ui.drag_pos = Some(l * 0.4);
        snap(&mut ui, "08-editor.png", w, h);
        // The cut is saved: dust on the left and right, then the rest grows.
        (ui.mo.still, ui.mo.fixed, ui.scale) = (false, Some(0.0), K);
        ui.cut_off();
        for n in 1..=6 {
            ui.mo.fixed = Some(0.09);
            snap(&mut ui, &format!("18-cut-{n}.png"), w, h);
        }
        (ui.dust, ui.snip) = (None, None);
        (ui.mo.still, ui.mo.fixed) = (true, None);
        ui.gain = 1.4;
        let b = ui.save_at;
        ui.menu = Some((b.right() - 228.0, b.y - 84.0, Menu::Save));
        snap(&mut ui, "08-editor-save.png", w, h);
        // For Discord: half done, then ready.
        ui.sharing = Some((first.clone(), 0.55));
        ui.menu = None;
        snap(&mut ui, "08-editor-discord.png", w, h);
        ui.sharing = None;
        ui.shared = Some((first.clone(), Instant::now()));
        snap(&mut ui, "08-editor-discord-ready.png", w, h);
        ui.shared = None;
        // The menu with the sounds: three of them, and a clip without separate sounds.
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        (ui.has, ui.parts) = (names(&["Game", "Voice chat", "Other sounds", "Microphone"]), [(0.8, true), (0.55, false), (0.0, false), (1.0, true), (1.0, true)]);
        let b = ui.sound_at;
        ui.menu = Some((b.x - 7.0, b.y - 6.0, Menu::Parts));
        snap(&mut ui, "08-editor-sounds.png", w, h);
        ui.has = names(&["Rocket League", "Discord", "Spotify", "A program with a very long name", "Microphone"]);
        snap(&mut ui, "08-editor-sounds-manual.png", w, h);
        ui.has = vec![];
        snap(&mut ui, "08-editor-sound.png", w, h);
        ui.parts = [(1.0, true); PARTS];
        ui.menu = None;
        ui.fail("Cut not saved");
        snap(&mut ui, "08-editor-small-error.png", MIN.0, MIN.1);
        ui.note = None;
        snap(&mut ui, "08-editor-wide.png", 1720.0, 720.0);
        ui.s.column = false;
        snap(&mut ui, "08-editor-no-column.png", w, h);
        ui.s.column = true;
        ui.full = Some(Default::default());
        snap(&mut ui, "08-editor-full.png", 1280.0, 720.0);
        ui.full = None;
        ui.drag_pos = None;

        ui.go(View { page: Page::Settings, clip: None });
        ui.s.mic = true;
        samples(&mut ui);
        ui.s.sound_device = "b".into();
        snap(&mut ui, "09-settings.png", w, h);
        let folder = std::mem::replace(&mut ui.s.folder, "C:\\Users\\You\\Videos\\OpenClip".into());
        snap(&mut ui, "09-settings-all.png", w, 1040.0);
        ui.s.games = vec![("D:\\Games\\Little Farm\\farm.exe".into(), "Little Farm".into()), ("D:\\Games\\Night\\night-win64.exe".into(), "A game with a very long name that does not fit in here".into())];
        snap(&mut ui, "09-settings-games.png", w, 1100.0);
        // The sound tracks by hand: no program, two, and four with the menu before the last one.
        ui.s.by_hand = true;
        snap(&mut ui, "09-settings-tracks-none.png", w, 1100.0);
        ui.s.programs = [("RocketLeague.exe", "Rocket League"), ("Discord.exe", "Discord"), ("a-very-long-name-of-a-file-for-windows.exe", "A program with a very long name that does not fit"), ("Spotify.exe", "Spotify")].map(|p| (format!("C:\\x\\{}", p.0), p.1.to_string())).to_vec();
        snap(&mut ui, "09-settings-tracks-four.png", w, 1100.0);
        ui.s.programs.truncate(2);
        snap(&mut ui, "09-settings-tracks.png", MIN.0, 1340.0);
        snap(&mut ui, "09-settings-tracks-wide.png", w, 1100.0);
        ui.programs = vec![("a".into(), "Spotify".into()), ("b".into(), "Brave Browser".into())];
        let b = ui.programs_at;
        ui.menu = Some((b.x + 12.0, b.bottom() - 4.0, Menu::Programs));
        snap(&mut ui, "09-settings-tracks-menu.png", w, 1100.0);
        (ui.menu, ui.menu_was) = (None, None);
        (ui.s.by_hand, ui.s.programs) = (false, vec![]);
        ui.programs = vec![("a".into(), "Little Farm".into()), ("b".into(), "Notepad++".into())];
        let b = ui.games_at;
        ui.menu = Some((b.x + 12.0, b.bottom() - 4.0, Menu::Games));
        snap(&mut ui, "09-settings-games-menu.png", w, 1100.0);
        (ui.menu, ui.menu_was) = (None, None);
        ui.s.games.clear();
        ui.s.folder = folder;
        ui.s.screen = "2".into();
        ui.s.stretch = true;
        snap(&mut ui, "09-settings-min-width.png", MIN.0, 1340.0);
        ui.s.stretch = false;
        ui.s.screen = String::new();
        let b = ui.device_at[0];
        ui.menu = Some((b.right() - DEVICE_W, b.bottom() + 4.0, Menu::Devices(false)));
        snap(&mut ui, "09-settings-devices.png", w, h);
        ui.menu = None;
        ui.s.format = 0;
        ui.s.encoder = "Intel\u{ae} Quick Sync Video H.264 Encoder MFT".into();
        ui.s.bitrate = 200;
        snap(&mut ui, "09-settings-encoder.png", w, 1100.0);
        let b = ui.encoder_at;
        ui.menu = Some((b.right() - DEVICE_W, b.bottom() + 4.0, Menu::Encoders));
        snap(&mut ui, "09-settings-encoders.png", w, 1100.0);
        ui.s.encoder = "gone".into();
        ui.menu = None;
        snap(&mut ui, "09-settings-encoder-gone.png", MIN.0, 1340.0);
        ui.s.encoder = String::new();
        ui.s.format = 1;
        snap(&mut ui, "09-settings-format.png", w, 1100.0);
        ui.s.format = crate::codec::AUTO;
        snap(&mut ui, "09-settings-format-auto.png", w, 1100.0);
        ui.s.format = 0;
        ui.s.bitrate = 12;
        (ui.menu, ui.menu_was) = (None, None);
        let sample = "screen=\\\\.\\DISPLAY1\nsrc_w=2560\nsrc_h=1440\nhz=144\nw=2560\nh=1440\nfps=60\nencoder=NVIDIA H.264 Encoder MFT\nconversion=Own shader\nlimit=24000000\nms=95000\nframes=5700\nlate=2\nimages=5600\nencoded=5600\nbytes=250000000\nring=85000000\nram=85000000\ndisk=0\nlost=1\nsound=1900000\ntracks=2\nsound_device=b\nmic_device=m\nopens=2\njumps=0\nsaved_ms=85\nsaved_bytes=62000000\nprivate=150000000\nworking=120000000\ncpu_ms=5000\nfails=0";
        let map = |t: &str| t.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>();
        ui.go(View { page: Page::Values, clip: None });
        snap(&mut ui, "20-values-off.png", w, h);
        ui.stats = map(sample);
        ui.stats_time = Instant::now();
        ui.stats_at = (ui.stats_time - std::time::Duration::from_secs(1), map(&sample.replace("=5700", "=5640").replace("=5600", "=5540").replace("=250000000", "=247400000").replace("=5000", "=4980")));
        snap(&mut ui, "20-values.png", w, h);
        ui.act(Act::Back);
        let k = ui.s.next_key();
        ui.s.more.extend(k);
        ui.keys_bad = 2;
        ui.s.clip_seconds = 90;
        snap(&mut ui, "09-settings-keys.png", w, h);
        let ink = |t: &str, a: u32| Ink { text: t.encode_utf16().collect(), sel: (a, t.len() as u32), caret: t.len() as u32, seconds: 90, ..Default::default() };
        (ui.field, ui.ink) = (Some((HWND::default(), Field::Length(0))), ink("1:30", 4));
        snap(&mut ui, "09-settings-length.png", w, h);
        (ui.mo.still, ui.field) = (false, None);
        ui.mo.fixed = Some(0.2);
        for n in 0..6 {
            snap(&mut ui, &format!("09-settings-length-{n}.png"), w, h);
            (ui.mo.fixed, ui.field) = (Some(0.03), Some((HWND::default(), Field::Length(0))));
        }
        (ui.mo.still, ui.mo.fixed, ui.field) = (true, None, None);
        while let Some(k) = ui.s.next_key() {
            ui.s.more.push(k);
        }
        ui.s.set_key(1, 0x77, 6);
        snap(&mut ui, "09-settings-narrow.png", 1016.0, 760.0);
        ui.s.more.truncate(1);
        ui.keys_bad = 0;
        ui.s.name = "My clip {game} {time}".into();
        ui.update = update::State::New("0.2.0".into());
        snap(&mut ui, "09-settings-text.png", w, h);
        (ui.field, ui.ink) = (Some((HWND::default(), Field::Text)), ink("My clip", 3));
        snap(&mut ui, "09-settings-typing.png", w, h);
        ui.field = None;
        ui.scroll_to = 9999.0;
        ui.clamp_scroll();
        ui.scroll = ui.scroll_to;
        snap(&mut ui, "09-settings-small.png", MIN.0, MIN.1);
        (ui.scroll, ui.scroll_to) = (0.0, 0.0);
        ui.update = update::State::Loading("0.2.0".into(), 0.45);
        ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
        snap(&mut ui, "19-update-loading.png", MIN.0, MIN.1);
        ui.update = update::State::Unknown;
        ui.go(View { page: Page::Library, clip: None });
        motion_strip(&mut ui, out, &first);
        ui.go(View { page: Page::Library, clip: None });
        // A clip turns to dust. The file stays: the clip only leaves the list of these pictures.
        ui.show(View { page: Page::Library, clip: None });
        snap(&mut ui, "16-dust-0.png", w, h);
        if let Some(p) = ui.found().get(1).map(|c| c.path.clone()) {
            (ui.mo.still, ui.mo.fixed, ui.scale) = (false, Some(0.0), K);
            snap(&mut ui, "16-dust-0.png", w, h);
            let (pics, order) = (ui.pictures(&[p.clone()]), ui.found());
            ui.clips.retain(|c| c.path != p);
            ui.to_dust(pics, &order);
            for n in 1..=5 {
                ui.mo.fixed = Some(0.11);
                snap(&mut ui, &format!("16-dust-{n}.png"), w, h);
            }
            ui.say("Clip deleted");
            ui.undo = Some(Undo { files: vec![], favs: vec![], view: ui.view.clone(), pos: 0.0, then: ui.view.clone() });
            snap(&mut ui, "17-undo.png", w, h);
            (ui.dust, ui.hold, ui.undo, ui.note) = (None, None, None, None);
            (ui.mo.still, ui.mo.fixed) = (true, None);
        }
        ui.clips.clear();
        for (n, filled, trouble) in [("a", Some(12_000), None), ("b", None, Some(Pill::Key)), ("c", None, Some(Pill::DiskFull)), ("d", None, Some(Pill::NoFolder))] {
            (ui.filled, ui.trouble) = (filled, trouble);
            snap(&mut ui, &format!("15-state-{n}.png"), MIN.0, MIN.1);
        }
        (ui.filled, ui.trouble, ui.film) = (None, None, Some(754_000));
        snap(&mut ui, "15-state-e.png", MIN.0, MIN.1);
        ui.film = None;
        ui.state = crate::app::WAITS;
        snap(&mut ui, "15-state-f.png", MIN.0, MIN.1);
        ui.state = 0;
        snap(&mut ui, "10-empty-not-running.png", w, h);

        // All signs of the save button, and the way from one to the next.
        let (pw, ph) = (900.0, 250.0);
        let (bmp, s) = ui.g.offscreen((pw * 2.0) as u32, (ph * 2.0) as u32, 2.0).expect("offscreen");
        let g = &*(&ui.g as *const Gfx);
        let c = s.canvas(g);
        s.rt.BeginDraw();
        c.clear(FRAME);
        ui.mo.still = false;
        let row = [(Pill::Start, Pill::Wait), (Pill::Paused, Pill::Save), (Pill::Save, Pill::Saving), (Pill::Saving, Pill::Saved), (Pill::Saving, Pill::Failed), (Pill::Saved, Pill::Save)];
        for (i, (a, b)) in row.into_iter().enumerate() {
            for t in 0..9 {
                ui.spin = (0.6 + t as f32 * 0.35, Instant::now());
                (ui.pill_old, ui.pill_now, ui.pill_at) = (a.sign(0.6), b, Instant::now() - std::time::Duration::from_millis(t as u64 * 55));
                let q = r(20.0 + t as f32 * 95.0, 10.0 + i as f32 * 39.0, 40.0, 30.0);
                c.fill(q, SMALL, if b == Pill::Failed { RED } else { C(0xe8e8e8, 1.0) });
                ui.pill_box = (q, WHITE);
                ui.draw_sign(&c);
            }
        }
        s.rt.EndDraw(None, None).expect("draw");
        ui.g.save_png(&bmp, &out.join("13-signs.png")).expect("png");
        ui.mo.still = true;

        // The tray menu, recording and without a game.
        use crate::tray::{self, Tray};
        let (pw, ph) = (2.0 * (tray::W + 2.0 * tray::PAD), tray::H + 2.0 * tray::PAD);
        let (bmp, s) = ui.g.offscreen((pw * K) as u32, (ph * K) as u32, K).expect("offscreen");
        let c = s.canvas(g);
        s.rt.BeginDraw();
        c.clear(C(0x3d4a55, 1.0));
        for (i, (state, film)) in [(2, 754_001), (crate::app::WAITS, 0)].into_iter().enumerate() {
            c.set_origin(i as f32 * pw / 2.0, 0.0);
            Tray { logo: tray::logo(g, K), state, film, autostart: i == 0, s: ui.s.clone(), at: Some(1), mo: Motion::new(true) }.draw(&c);
        }
        s.rt.EndDraw(None, None).expect("draw");
        ui.g.save_png(&bmp, &out.join("14-tray-menu.png")).expect("png");

        // All popups on one picture, on a bright and dark ground like a game.
        let (pw, ph) = (640.0, 630.0);
        let (bmp, s) = ui.g.offscreen((pw * K) as u32, (ph * K) as u32, K).expect("offscreen");
        let c = s.canvas(&ui.g);
        s.rt.BeginDraw();
        c.clear(C(0x3d4a55, 1.0));
        c.fill_v(r(0.0, 0.0, pw, ph), 0.0, C(0x8496a3, 1.0), C(0x28323a, 1.0));
        use crate::toast::{Kind, Toast};
        let img = ui.imgs.get(&first).cloned();
        for (i, kind) in [Kind::Saved, Kind::Ready, Kind::Failed, Kind::NoGame, Kind::Waits, Kind::Hotkey, Kind::Stopped, Kind::Again, Kind::Update, Kind::Filming, Kind::Filmed, Kind::FilmFull, Kind::FilmFailed, Kind::FilmKept].into_iter().enumerate() {
            let t = Toast { kind, img: img.clone(), len: Some(30.0), hotkey: "F8".into(), keys: "F8 30 s, F9 2 min".into(), record: Some("Ctrl+F8".into()) };
            let (x, y) = (16.0 + (i % 2) as f32 * 300.0, 4.0 + (i / 2) as f32 * 100.0);
            c.set_origin(x, y);
            t.draw(&c, Some(0.62));
        }
        s.rt.EndDraw(None, None).expect("draw");
        ui.g.save_png(&bmp, &out.join("11-popups.png")).expect("png");
        println!("done");
    }
}

/// Six moments of three movements: sort, open a clip, open the menu.
#[cfg(test)]
unsafe fn motion_strip(ui: &mut Ui, out: &Path, clip: &Path) {
    let g = &*(&ui.g as *const Gfx);
    let (w, h, k) = (900.0, 560.0, 0.5);
    let Ok((bmp, s)) = g.offscreen((w * k) as u32, (h * k) as u32, k) else { return };
    (ui.w, ui.h) = (w, h);
    ui.mo.still = false;
    ui.mo.fixed = Some(0.016);
    ui.img_at.clear();
    let mut n = 0;
    for step in 0..4 {
        match step {
            1 => ui.s.sort = 4,
            2 => {
                ui.s.volume = 0;
                ui.go(View { page: Page::Viewer, clip: Some(clip.to_path_buf()) })
            }
            3 => ui.menu = Some((500.0, 200.0, Menu::Clip(clip.to_path_buf()))),
            _ => {}
        }
        for f in 0..90 {
            s.rt.BeginDraw();
            ui.draw(&s.canvas(g));
            let _ = s.rt.EndDraw(None, None);
            if step > 0 && [3, 8, 14, 24].contains(&f) {
                n += 1;
                let _ = g.save_png(&bmp, &out.join(format!("12-motion-{n}.png")));
            }
        }
    }
    println!("motion at rest: {}", !ui.mo.busy);
    ui.s.sort = 0;
    ui.menu = None;
    ui.mo.fixed = None;
    ui.mo.still = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimized window is some 150 pixels wide, and Windows can still ask for a picture.
    #[test]
    fn tiny_window() {
        unsafe {
            start_media();
            let dir = std::env::temp_dir().join("openclip-no-clips");
            let mut ui = Ui::new(HWND::default(), Settings { folder: dir, ..Default::default() }).unwrap();
            for i in 0..3 {
                let path = PathBuf::from(format!("C:\\none\\clip {i}.mp4"));
                ui.clips.push(Clip { path, time: SystemTime::now(), bytes: 5_000_000, len: Some(40.0), game: None });
            }
            let clip = Some(ui.clips[1].path.clone());
            for (w, h) in [(1.0, 1.0), (107.0, 19.0), (150.0, 28.0), (160.0, 28.0), (237.0, 39.0), (300.0, 900.0), (1920.0, 20.0)] {
                for page in [Page::Library, Page::Viewer, Page::Editor, Page::Settings, Page::Values] {
                    for (still, look, down) in [(true, (0.0, 1.0), None), (false, (0.0, 1.0), Some(Act::TrimB)), (false, (0.4, 0.6), Some(Act::End(0, true))), (false, (0.4, 0.6), Some(Act::Gain))] {
                        ui.mo.still = still;
                        ui.view = View { page, clip: clip.clone().filter(|_| matches!(page, Page::Viewer | Page::Editor)) };
                        ui.set_pieces(&[(1.0, 5.0), (5.0, 10.0), (20.0, 30.0)]);
                        (ui.look, ui.drag_pos, ui.wave) = (look, Some(15.0), vec![0.5; 240]);
                        ui.down = down.map(|a| (a, r(0.0, 0.0, w, h), 0.0, 0.0));
                        ui.mouse = (w / 2.0, h / 2.0);
                        (ui.w, ui.h) = (w, h);
                        let g = &*(&ui.g as *const Gfx);
                        let (_b, s) = g.offscreen(w as u32, h as u32, 1.0).unwrap();
                        for _ in 0..2 {
                            s.rt.BeginDraw();
                            ui.draw(&s.canvas(g));
                            s.rt.EndDraw(None, None).unwrap();
                        }
                    }
                }
            }
        }
    }

    /// At every window size, nothing that can be clicked is outside or on top of something else.
    #[test]
    fn fits_all_sizes() {
        unsafe {
            start_media();
            let dir = std::env::temp_dir().join("openclip-no-clips");
            let mut ui = Ui::new(HWND::default(), Settings { folder: dir, ..Default::default() }).unwrap();
            ui.mo.still = true;
            ui.state = 2;
            ui.keys_bad = 1;
            ui.s.mic = true;
            ui.capture_key = Some(0);
            ui.s.more = vec![settings::Key { vk: 0x7a, mods: 15, seconds: 599 }];
            ui.s.clip_seconds = 599;
            ui.s.games = vec![("C:\\a\\a long file name of a game.exe".into(), "A long name".into()), ("C:\\b.exe".into(), "B".into())];
            ui.trouble = Some(Pill::Key);
            (ui.film, ui.record_bad) = (Some(36_000_000), true);
            ui.update = update::State::New("10.20.30".into());
            for i in 0..9 {
                ui.screens.push(screens::Screen { name: format!("\\\\.\\DISPLAY{i}"), id: i.to_string(), model: "A monitor with a long name".into(), at: (i * 1920, i % 2 * 1080, 1920, 1080), hz: 60 });
                let path = PathBuf::from(format!("C:\\none\\A long name for a clip {i}.mp4"));
                ui.clips.push(Clip { path, time: SystemTime::now(), bytes: 5_000_000_000, len: Some(4000.0), game: None });
            }
            let clip = Some(ui.clips[1].path.clone());
            let whole = |a: &Act| matches!(a, Act::Play | Act::Open(_) | Act::Nothing | Act::Seek | Act::TrimA | Act::TrimB | Act::End(..) | Act::Search);
            let mut check = |w: f32, h: f32| {
                let mut bad = vec![];
                let none = HWND::default();
                for (page, field) in [(Page::Library, None), (Page::Viewer, None), (Page::Editor, None), (Page::Settings, None), (Page::Settings, Some((none, Field::Length(0)))), (Page::Values, None)] {
                    (ui.field, ui.ink.seconds) = (field, 95);
                    ui.view = View { page, clip: clip.clone().filter(|_| matches!(page, Page::Viewer | Page::Editor)) };
                    // Two parts that touch, and a hole with the playhead in it.
                    ui.set_pieces(&[(10.0, 500.0), (500.0, 1000.0), (2000.0, 3000.0)]);
                    ui.drag_pos = Some(1500.0);
                    ui.gain = 1.5;
                    ui.s.name = "My own long text {game} {date} {time}".into();
                    ui.wave = vec![0.5; 240];
                    (ui.w, ui.h) = (w, h);
                    let g = &*(&ui.g as *const Gfx);
                    let (_b, s) = g.offscreen(w as u32, h as u32, 1.0).unwrap();
                    s.rt.BeginDraw();
                    ui.draw(&s.canvas(g));
                    s.rt.EndDraw(None, None).unwrap();
                    for (i, (a, x)) in ui.hits.iter().enumerate() {
                        if a.x < 0.0 || a.right() > w + 0.5 || a.w < 12.0 {
                            bad.push(format!("{w}x{h} {page:?}: {x:?} at {a:?}"));
                        }
                        for (b, y) in &ui.hits[i + 1..] {
                            let over = a.right().min(b.right()) - a.x.max(b.x) > 0.5 && a.bottom().min(b.bottom()) - a.y.max(b.y) > 0.5;
                            if over && !whole(x) {
                                bad.push(format!("{w}x{h} {page:?}: {x:?} under {y:?}"));
                            }
                        }
                    }
                    // The time line must stay useful.
                    if let Some(t) = ui.hits.iter().find(|h| h.1 == Act::Seek) {
                        if t.0.w < 90.0 {
                            bad.push(format!("{w}x{h} {page:?}: time line {} px", t.0.w));
                        }
                    }
                }
                bad
            };
            for (w, h) in [MIN, (1120.0, 1400.0), (1200.0, 740.0), (1920.0, 720.0), WIN, (1920.0, 1040.0), (3440.0, 1400.0)] {
                let bad = check(w, h);
                assert!(bad.is_empty(), "{}", bad.join("\n"));
            }
            // How far the layout would go. `MIN` has room above that.
            let mut w = MIN.0;
            while check(w - 10.0, MIN.1).is_empty() && w > 300.0 {
                w -= 10.0;
            }
            println!("the layout works down to a width of {w}; then: {:?}", check(w - 10.0, MIN.1).first());
        }
    }

    unsafe fn pump(ms: u128) {
        let t = Instant::now();
        while t.elapsed().as_millis() < ms {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Draw until nothing moves. It must come to rest, or the window would use power all the time.
    unsafe fn settle() {
        let t = Instant::now();
        loop {
            (*UI).paint();
            if !(*UI).mo.busy {
                break;
            }
            assert!(t.elapsed().as_secs() < 3, "the motion does not stop");
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    unsafe fn mouse(h: HWND, msg: u32, x: f32, y: f32) {
        let k = (*UI).scale;
        let l = ((y * k) as i32 as isize) << 16 | ((x * k) as i32 as isize & 0xffff);
        SendMessageW(h, msg, WPARAM(0), LPARAM(l));
        (*UI).paint();
    }

    #[track_caller]
    unsafe fn place(f: impl Fn(&Act) -> bool) -> R {
        let ui = &mut *UI;
        ui.paint();
        let see = |ui: &Ui| ui.hits.iter().rev().find(|h| f(&h.1)).map(|h| h.0);
        // Outside of the window: scroll until it is there, as a user does.
        let mut y = 0.0;
        while see(ui).is_none() && y < ui.content {
            ui.scroll_to = y;
            ui.clamp_scroll();
            let t = Instant::now();
            while (ui.scroll - ui.scroll_to).abs() > 0.5 && t.elapsed().as_millis() < 1000 {
                pump(10);
                ui.paint();
            }
            y += 200.0;
        }
        see(ui).expect("place not found")
    }

    #[track_caller]
    unsafe fn click(h: HWND, f: impl Fn(&Act) -> bool) {
        let b = place(f);
        let (x, y) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
        mouse(h, WM_MOUSEMOVE, x, y);
        mouse(h, WM_LBUTTONDOWN, x, y);
        mouse(h, WM_LBUTTONUP, x, y);
    }

    #[test]
    fn disk_states() {
        let here = std::env::temp_dir();
        assert!(disk(&here, 1).is_none());
        assert!(disk(&here.join("not there").join("yet"), 1).is_none(), "the recorder makes this folder");
        assert!(disk(&here, u64::MAX) == Some(Pill::DiskFull));
        let gone = ('E'..='Z').map(|c| PathBuf::from(format!("{c}:\\"))).find(|p| !p.exists()).unwrap();
        assert!(disk(&gone.join("Clips"), 1) == Some(Pill::NoFolder));
    }

    #[test]
    fn known_clips_stay_known() {
        let clip = |n: usize, bytes, len, game: Option<&str>| Clip {
            path: format!("C:\\Clips\\Rocket League 2026-12-26 {n:05}.mp4").into(),
            time: std::time::SystemTime::UNIX_EPOCH,
            bytes,
            len,
            game: game.map(|g| g.into()),
        };
        let old: Vec<Clip> = (0..5000).map(|n| clip(n, n as u64, Some(n as f64), Some("Game"))).collect();
        // 0 is gone, 7 has another size, 5000 is new.
        let mut new: Vec<Clip> = (1..=5000).rev().map(|n| clip(n, if n == 7 { 1 } else { n as u64 }, None, None)).collect();
        let t = Instant::now();
        let other: Vec<PathBuf> = keep_known(&mut new, &old).iter().map(|c| c.path.clone()).collect();
        println!("5000 clips: {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(other, [clip(5000, 0, None, None).path, clip(7, 0, None, None).path]);
        for (i, c) in new.iter().enumerate() {
            let n = 5000 - i;
            let known = n != 5000 && n != 7;
            assert_eq!((c.len, c.game.is_some()), (known.then_some(n as f64), known), "{n}");
        }
    }

    /// Time for one picture in each view, in a hidden window. Uses the same folder as `click_through`.
    #[test]
    #[ignore]
    fn paint_time() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            let h = create().expect("window");
            let ui = &mut *UI;
            ui.s = Settings { folder: dir, volume: 0, ..Default::default() };
            ui.rescan();
            ui.paint();
            pump(1200);
            let ms = |f: &mut dyn FnMut()| {
                let t = Instant::now();
                for _ in 0..60 {
                    f();
                }
                t.elapsed().as_secs_f32() * 1000.0 / 60.0
            };
            let t = Instant::now();
            let n = media::scan(&ui.s.folder).len();
            println!("{n} clips, scan {:.2} ms, games {:?}", t.elapsed().as_secs_f32() * 1000.0, ui.games().iter().map(|g| format!("{} {}", g.1, g.2)).collect::<Vec<_>>());
            println!("wait for the screen: {:.2} ms", ms(&mut || next_frame()));
            let clip = Some(ui.clips[0].path.clone());
            for page in [Page::Library, Page::Settings, Page::Values, Page::Editor, Page::Viewer] {
                let t = Instant::now();
                ui.show(View { page, clip: clip.clone().filter(|_| matches!(page, Page::Viewer | Page::Editor)) });
                ui.paint();
                let first = t.elapsed().as_secs_f32() * 1000.0;
                // Until all thumbnails on the screen are there.
                while ui.shown.iter().any(|c| !ui.imgs.contains_key(&c.0.path)) && t.elapsed().as_secs() < 3 {
                    pump(5);
                }
                println!("{page:?}: first picture after {first:.1} ms, all thumbnails after {:.0} ms, {} loaded", t.elapsed().as_secs_f32() * 1000.0, (*UI).imgs.len());
                ui.paint();
                pump(1500);
                if let Some(p) = &ui.player {
                    p.play(false);
                }
                settle();
                println!("{page:?}: paint {:.2} ms", ms(&mut || ui.paint()));
            }
            {
                let (v, b) = (r(0.0, 0.0, 1100.0, 619.0), r(60.0, 540.0, 980.0, 52.0));
                let img = Img { w: 1920, h: 1080, px: vec![90; 1920 * 1080 * 4] };
                let g = &*(&ui.g as *const Gfx);
                println!("frosted glass: {:.2} ms", ms(&mut || {
                    let s = ui.surf.as_ref().unwrap();
                    s.rt.BeginDraw();
                    s.canvas(g).frost(&img, v, b, BIG);
                    let _ = s.rt.EndDraw(None, None);
                }));
            }
            for (name, w, h) in [("card", 360usize, 270usize), ("video", 1700, 956)] {
                let p = Piece { px: vec![180; w * h * 4], w, h, x: 60.0, y: 60.0 };
                let t = Instant::now();
                let mut d = Dust::new(vec![p], (1920.0, 1080.0), r(0.0, 0.0, 1920.0, 1080.0), 1.0).unwrap();
                let first = t.elapsed().as_secs_f32() * 1000.0;
                let g = &*(&ui.g as *const Gfx);
                println!("dust of a {name}: start {first:.1} ms, picture {:.2} ms", ms(&mut || {
                    d.t = (d.t + 0.02) % 1.2;
                    let s = ui.surf.as_ref().unwrap();
                    s.rt.BeginDraw();
                    d.draw(&s.canvas(g));
                    let _ = s.rt.EndDraw(None, None);
                }));
            }
            println!("the sign in the save button: {:.2} ms", ms(&mut || {
                ui.pill_now = Pill::Save;
                let c = ui.surf.as_ref().unwrap() as *const Surface;
                (*c).rt.BeginDraw();
                let g = &*(&ui.g as *const Gfx);
                let c = (*c).canvas(g);
                c.fill(ui.pill_box.0, 0.0, ui.pill_box.1);
                ui.draw_sign(&c);
                let _ = c.s.rt.EndDraw(None, None);
            }));
            ui.act(Act::Play);
            println!("step while a clip plays: {:.2} ms, with paint", ms(&mut || {
                std::thread::sleep(std::time::Duration::from_millis(17));
                let t = Instant::now();
                ui.step();
                ui.paint();
                STEP.with(|s| s.set(s.get() + t.elapsed().as_secs_f32() * 1000.0 / 60.0));
            }) * 0.0 + STEP.with(|s| s.get()));
            let _ = DestroyWindow(h);
        }
    }

    /// The first view change right after the start, as after a click on the tray icon. `OPENCLIP_PAGE` = editor or settings.
    #[test]
    #[ignore]
    fn first_change() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            let page = if std::env::var("OPENCLIP_PAGE").map_or(false, |p| p == "settings") { Page::Settings } else { Page::Editor };
            let t = Instant::now();
            let mut last = 0.0;
            let mut lap = |name: &str| {
                let now = t.elapsed().as_secs_f32() * 1000.0;
                println!("{:>7.1} ms  {name}", now - last);
                last = now;
            };
            let h = create().expect("window");
            lap("window");
            let ui = &mut *UI;
            ui.s = Settings { folder: dir, volume: 0, ..Default::default() };
            ui.rescan();
            lap("clips");
            ui.paint();
            lap("first picture");
            ui.act(Act::Go(page));
            lap("change of the view");
            for i in 0..60 {
                let a = Instant::now();
                let mut m = MSG::default();
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let b = Instant::now();
                    DispatchMessageW(&m);
                    if b.elapsed().as_millis() > 12 {
                        println!("   message {:#x} {}: {:.1} ms", m.message, m.wParam.0, b.elapsed().as_secs_f32() * 1000.0);
                    }
                }
                let b = a.elapsed();
                ui.paint();
                if a.elapsed().as_millis() > 12 {
                    println!("   picture {i}: messages {:.1} ms, all {:.1} ms", b.as_secs_f32() * 1000.0, a.elapsed().as_secs_f32() * 1000.0);
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
            lap("60 pictures");
            ui.act(Act::Go(Page::Library));
            lap("back to the library");
            // To the editor and away at once: the player is not ready yet.
            for _ in 0..5 {
                ui.act(Act::Go(Page::Editor));
                ui.paint();
                ui.act(Act::Go(Page::Settings));
                ui.paint();
            }
            lap("ten fast changes, with pictures");
            pump(500);
            let _ = DestroyWindow(h);
        }
    }

    /// The real loop with a window that is outside of the screen: how many pictures does a movement get?
    #[test]
    #[ignore]
    fn real_motion() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            let h = create().expect("window");
            let ui = &mut *UI;
            ui.s = Settings { folder: dir, volume: 0, ..Default::default() };
            ui.rescan();
            let _ = SetWindowPos(h, None, -9000, 100, 1280, 800, SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let go = |ms: u64| run_loop(h, Some(Instant::now() + std::time::Duration::from_millis(ms)));
            go(1500);
            // The whole window is client area: Windows has no place for a line around it.
            let (mut wr, mut cr) = (RECT::default(), RECT::default());
            let _ = GetWindowRect(h, &mut wr);
            let _ = GetClientRect(h, &mut cr);
            assert_eq!((wr.right - wr.left, wr.bottom - wr.top), (cr.right, cr.bottom), "frame");
            let edge = |x: i32, y: i32| SendMessageW(h, WM_NCHITTEST, WPARAM(0), LPARAM(((wr.top + y) as isize) << 16 | ((wr.left + x) as isize & 0xffff))).0 as u32;
            assert_eq!((edge(2, 300), edge(1, 1), edge(cr.right - 2, 300), edge(500, cr.bottom - 2), edge(cr.right - 2, cr.bottom - 2)), (HTLEFT, HTTOPLEFT, HTRIGHT, HTBOTTOM, HTBOTTOMRIGHT));
            println!("still {}, size {}x{}", ui.mo.still, ui.w, ui.h);
            for page in [Page::Settings, Page::Library] {
                let b = ui.hits.iter().find(|x| x.1 == Act::Go(page)).unwrap().0;
                let l = LPARAM((((b.y + 9.0) * ui.scale) as isize) << 16 | ((b.x + 9.0) * ui.scale) as isize);
                FRAMES.with(|f| f.borrow_mut().clear());
                let n = ui.mo.number();
                let t = Instant::now();
                for m in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
                    let _ = PostMessageW(h, m, WPARAM(0), l);
                }
                go(900);
                let f = FRAMES.with(|f| f.borrow().clone());
                println!("{page:?}: {} pictures", ui.mo.number() - n);
                println!("  {}", f.iter().take(60).map(|x| format!("{:.0}:{:.2}", x.0.duration_since(t).as_secs_f32() * 1000.0, x.1)).collect::<Vec<_>>().join(" "));
            }
            let _ = DestroyWindow(h);
        }
    }

    // A window in place of the recorder. It records nothing: it only answers the questions of the button.
    thread_local!(pub static FAKE: Cell<Option<isize>> = const { Cell::new(None) });
    thread_local!(static ANSWER: Cell<(isize, isize)> = const { Cell::new((1, 0)) });

    unsafe extern "system" fn fake(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let (state, ms) = ANSWER.with(|a| a.get());
        match msg {
            WM_APP_STATUS => LRESULT(state),
            WM_APP_INFO => LRESULT(if wp.0 == 1 { ms + 1 } else { 1 }),
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }

    /// The button from the start of the recorder until the buffer is full, with the real timer.
    #[test]
    #[ignore]
    fn buffer_fills() {
        unsafe {
            let c = WNDCLASSW { lpfnWndProc: Some(fake), lpszClassName: w!("openclip_fake"), ..Default::default() };
            RegisterClassW(&c);
            let f = CreateWindowExW(WINDOW_EX_STYLE(0), w!("openclip_fake"), w!("fake"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, None, None).unwrap();
            FAKE.with(|x| x.set(Some(f.0 as isize)));
            let h = create().expect("window");
            let ui = &mut *UI;
            ui.s = Settings { folder: std::env::temp_dir().join("openclip none"), clip_seconds: 5, ..Default::default() };
            let _ = SetWindowPos(h, None, -9000, 100, 1280, 800, SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let t = Instant::now();
            let mut seen = vec![];
            let (mut checks, mut pictures) = (0, HashSet::new());
            while t.elapsed().as_millis() < 8500 {
                let ms = t.elapsed().as_millis() as isize - 1000;
                ANSWER.with(|a| a.set(if ms < 0 { (1, 0) } else { (2, ms.min(5000)) }));
                run_loop(h, Some(Instant::now() + std::time::Duration::from_millis(250)));
                let b = ui.pill_box.0;
                // The next picture shows what the timer read: the white part is as large as the part of the buffer.
                let drawn = ui.mo.number();
                ui.paint();
                if let (Some(f), true) = (ui.fill_now(), ui.pill_at.elapsed().as_millis() > 700) {
                    let part = (ui.pill_edge.0 - ui.pill_at_x.0) / ui.pill_at_x.1;
                    assert!((part - f as f32 / 5000.0).abs() < 0.03, "part {part}, {f} ms");
                    checks += 1;
                }
                pictures.insert(drawn);
                seen.push((ui.state, ui.filled, ui.trouble.is_some(), (ui.pill_edge.0 - b.x).round()));
            }
            for s in &seen {
                println!("{s:?}");
            }
            // This window never has the focus, and there are new pictures all the same.
            assert!(checks >= 3 && pictures.len() >= 5, "{checks} checks, {} pictures", pictures.len());
            assert!(seen.last().unwrap().1.is_none() && !seen.last().unwrap().2);
            assert!((ui.pill_edge.0 - ui.pill_at_x.0 - ui.pill_at_x.1).abs() < 0.5, "not white at the end");
            // A save in the background changes the button in one picture.
            for event in [2, 1] {
                ui.recorder_event(event);
                ui.paint();
                assert!(!ui.mo.busy);
            }
            let _ = DestroyWindow(h);
        }
    }

    thread_local!(pub static FRAMES: std::cell::RefCell<Vec<(Instant, f32)>> = Default::default());

    thread_local!(static STEP: Cell<f32> = const { Cell::new(0.0) });

    /// The pictures of all views, from the test program: this needs no release build.
    #[test]
    #[ignore]
    fn pictures() {
        let v = |n: &str| PathBuf::from(std::env::var(n).expect(n));
        shots(&v("OPENCLIP_SHOTS"), &v("OPENCLIP_TEST_CLIPS"));
    }

    /// The way of a hand from one place to another: a slight curve that goes a little too far,
    /// and a second small move that corrects it. The speed has one peak, before the middle.
    fn hand(from: (f32, f32), to: (f32, f32), count: usize, seed: i32) -> Vec<(f32, f32)> {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let d = dx.hypot(dy);
        if d < 0.5 {
            return vec![to; count];
        }
        let (ux, uy) = (dx / d, dy / d);
        let side = if seed % 2 == 0 { 1.0 } else { -1.0 };
        // Too far along the way, and beside the target.
        let (far, off) = if d > 60.0 { ((d * 0.035).min(14.0), side * (d * 0.02).min(7.0)) } else { (0.0, 0.0) };
        let ease = |t: f32| { let t = t.within(0.0, 1.0); t * t * t * (10.0 - 15.0 * t + 6.0 * t * t) };
        (1..=count)
            .map(|i| {
                let t = i as f32 / count as f32;
                let a = ease((t / 0.8).min(1.0).powf(0.82));
                let b = ease((t - 0.7) / 0.3);
                let shake = (i as f32 * 1.7 + seed as f32).sin() * 0.5 * (4.0 * a * (1.0 - a));
                let along = (d + far) * a - far * b;
                let beside = off * (a - b) + side * d.min(500.0) * 0.06 * (a * std::f32::consts::PI).sin() + shake;
                (from.0 + ux * along - uy * beside, from.1 + uy * along + ux * beside)
            })
            .collect()
    }

    /// The pictures of the README: views, popups, tray menu, and the frames of the short film.
    /// `docs/readme/make.py` puts them together. OPENCLIP_TEST_CLIPS has one folder for each game.
    #[test]
    #[ignore]
    fn showcase() {
        let v = |n: &str| PathBuf::from(std::env::var(n).expect(n));
        let (out, clips) = (v("OPENCLIP_SHOTS"), v("OPENCLIP_TEST_CLIPS"));
        unsafe {
            start_media();
            let _ = std::fs::create_dir_all(out.join("film"));
            let mut ui = Ui::new(HWND::default(), Settings { folder: clips, volume: 0, ..Default::default() }).unwrap();
            ui.queue.bell.notify_all();
            (ui.state, ui.autostart, ui.mo.still) = (2, true, true);
            let g = &*(&ui.g as *const Gfx);
            let wait = |ui: &mut Ui, ms: u64| {
                let t = Instant::now();
                while t.elapsed().as_millis() < ms as u128 {
                    let mut m = MSG::default();
                    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&m);
                    }
                    ui.worker_results();
                    ui.player_event();
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
            };
            // Until the player has a picture and the editor has its timeline.
            let ready = |ui: &mut Ui| {
                let t = Instant::now();
                while t.elapsed().as_secs() < 10 && (ui.player.as_ref().map_or(true, |p| p.frame.is_none()) || (ui.view.page == Page::Editor && (ui.wave.is_empty() || ui.strip.iter().any(|s| s.1.is_none())))) {
                    wait(ui, 20);
                }
                if let Some(p) = &ui.player {
                    p.play(false);
                }
            };
            let snap = |ui: &mut Ui, name: &str, (w, h): (f32, f32), k: f32| {
                (ui.w, ui.h, ui.scale) = (w, h, k);
                let (bmp, s) = g.offscreen((w * k) as u32, (h * k) as u32, k).unwrap();
                for _ in 0..2 {
                    s.rt.BeginDraw();
                    ui.draw(&s.canvas(g));
                    s.rt.EndDraw(None, None).unwrap();
                    wait(ui, 700);
                }
                g.save_png(&bmp, &out.join(name)).unwrap();
            };
            let seek = |ui: &mut Ui, t: f64| {
                ui.player.as_ref().unwrap().seek(t);
                ui.drag_pos = Some(t);
                wait(ui, 500);
            };

            let big = 1.5;
            // The first time asks for the pictures of the clips. Three lines of clips need less than the whole window.
            snap(&mut ui, "library.png", WIN, big);
            wait(&mut ui, 5000);
            snap(&mut ui, "library.png", (WIN.0, 690.0), big);
            // The newest clip is the one of the film. The second one is for the player.
            let (first, second) = (ui.clips[0].path.clone(), ui.clips[1].path.clone());
            ui.go(View { page: Page::Viewer, clip: Some(second) });
            ready(&mut ui);
            seek(&mut ui, 5.2);
            ui.s.volume = 80;
            snap(&mut ui, "viewer.png", WIN, big);
            ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
            ready(&mut ui);
            seek(&mut ui, 9.7);
            ui.set_pieces(&[(7.2, 11.2)]);
            snap(&mut ui, "editor.png", WIN, big);
            ui.go(View { page: Page::Settings, clip: None });
            ui.s.mic = true;
            let k = ui.s.next_key();
            ui.s.more.extend(k);
            let folder = std::mem::replace(&mut ui.s.folder, "C:\\Users\\You\\Videos\\OpenClip".into());
            super::samples(&mut ui);
            // High enough for the whole page.
            snap(&mut ui, "settings.png", (WIN.0, 1470.0), big);
            ui.s.folder = folder;

            // The tray menu, the sound menu and two popups, on nothing.
            use crate::toast::{self, Kind, Toast};
            use crate::tray::{self, Tray};
            let alone = |name: &str, w: f32, h: f32, f: &mut dyn FnMut(&Canvas)| {
                let (bmp, s) = g.offscreen((w * 2.0) as u32, (h * 2.0) as u32, 2.0).unwrap();
                s.rt.BeginDraw();
                s.rt.Clear(None);
                f(&s.canvas(g));
                s.rt.EndDraw(None, None).unwrap();
                g.save_png(&bmp, &out.join(name)).unwrap();
            };
            let (keys, img, len) = (ui.s.clone(), ui.imgs.get(&first).cloned(), ui.clips[0].len);
            alone("tray.png", tray::W + 2.0 * tray::PAD, tray::H + 2.0 * tray::PAD, &mut |c| Tray { logo: tray::logo(g, 2.0), state: 2, film: 0, autostart: true, s: keys.clone(), at: Some(0), mo: Motion::new(true) }.draw(c));
            for (name, kind) in [("saved.png", Kind::Saved), ("ready.png", Kind::Ready)] {
                alone(name, toast::W + 2.0 * toast::PAD, toast::H + 2.0 * toast::PAD, &mut |c| Toast { kind, img: img.clone(), len: len.map(|l| l as _), hotkey: "F8".into(), keys: keys.keys_text(), record: None }.draw(c, Some(0.62)));
            }
            let (pad, high, size) = (tray::PAD, 156.0, (ui.w, ui.h));
            (ui.has, ui.parts) = (["Game", "Voice chat", "Other sounds", "Microphone"].map(String::from).to_vec(), [(0.8, true), (0.55, true), (0.3, true), (1.0, true), (1.0, true)]);
            (ui.w, ui.h, ui.menu) = (PARTS_W + 2.0 * pad, high + 2.0 * pad, Some((pad, pad + high, Menu::Parts)));
            alone("sounds.png", ui.w, ui.h, &mut |c| ui.draw_menu(c));
            (ui.menu, ui.menu_was, ui.has, ui.parts) = (None, None, vec![], [(1.0, true); PARTS]);
            (ui.w, ui.h) = size;
            if std::env::var("OPENCLIP_NO_FILM").is_ok() {
                return;
            }

            // The film: 30 pictures per second, and the last one leads into the first one.
            // The mouse is only noted, `make.py` draws it.
            ui.s.more.clear();
            ui.go(View { page: Page::Library, clip: None });
            let size = MIN;
            snap(&mut ui, "film/start.png", size, big);
            (ui.mo.still, ui.mo.fixed, ui.scale) = (false, Some(1.0 / 30.0), big);
            let (bmp, s) = g.offscreen((size.0 * big) as u32, (size.1 * big) as u32, big).unwrap();
            let home = (668.0f32, 447.0f32);
            // The first pictures only bring everything to rest.
            let (mut n, mut at, mut log, mut told) = (-30i32, home, String::new(), 0);
            // The place in the clip while it plays.
            let play = std::cell::Cell::new(None::<f64>);
            let count = std::cell::Cell::new(0);
            const QUARTER: i32 = 28;
            let mut roll = |ui: &mut Ui, pictures: usize, to: (f32, f32)| {
                for p in hand(at, to, pictures, n) {
                    (at, ui.mouse) = (p, p);
                    ui.moved = Instant::now();
                    if ui.down.is_some() {
                        ui.drag();
                    }
                    if let Some(t) = play.get() {
                        play.set(Some(t + 1.0 / 30.0));
                        ui.player.as_ref().unwrap().seek(t);
                        ui.drag_pos = Some(t);
                    }
                    let t = Instant::now();
                    while t.elapsed().as_millis() < 400 && ui.player.as_ref().map_or(false, |p| p.seeking()) {
                        wait(ui, 4);
                    }
                    // A message goes after 2.5 seconds in the time of the film.
                    told = if ui.note.is_some() { told + 1 } else { 0 };
                    if let Some(m) = &mut ui.note {
                        m.1 = Instant::now() - std::time::Duration::from_millis(told * 33);
                    }
                    if told > 75 {
                        ui.note = None;
                    }
                    // The balls turn a quarter in a whole number of pictures, so the film has no jump there.
                    ui.spin = (std::f32::consts::FRAC_PI_2 * n.rem_euclid(QUARTER) as f32 / QUARTER as f32, Instant::now() + std::time::Duration::from_secs(1));
                    s.forget("video");
                    // Only for the pause sign.
                    if let (Some(_), Some(p)) = (play.get(), &ui.player) {
                        p.play(true);
                    }
                    s.rt.BeginDraw();
                    ui.draw(&s.canvas(g));
                    s.rt.EndDraw(None, None).unwrap();
                    if let (Some(_), Some(p)) = (play.get(), &ui.player) {
                        p.play(false);
                    }
                    if n >= 0 {
                        let a = ui.down.as_ref().map(|d| d.0.clone()).or_else(|| ui.at(p.0, p.1).map(|h| h.1));
                        let kind = match a {
                            Some(Act::Gain) => "ns",
                            Some(Act::TrimA | Act::TrimB) => "we",
                            _ => "arrow",
                        };
                        g.save_png(&bmp, &out.join(format!("film/{n:04}.png"))).unwrap();
                        log += &format!("{} {} {kind}\n", p.0, p.1);
                    }
                    n += 1;
                    count.set(n);
                }
            };
            // A place on something, not exactly in the middle.
            let on = |ui: &Ui, dx: f32, dy: f32, f: &dyn Fn(&Act) -> bool| {
                let (b, a) = ui.hits.iter().rev().find(|h| f(&h.1)).expect("place").clone();
                ((b.x + b.w * dx, b.y + b.h * dy), b, a)
            };
            // The hand rests for a moment, then the button goes down and up.
            macro_rules! click {
                ($b:expr, $a:expr, $p:expr) => {
                    roll(&mut ui, 4, $p);
                    ui.down = Some(($a, $b, $p.0, $p.1));
                    roll(&mut ui, 3, $p);
                    ui.down = None;
                };
            }
            roll(&mut ui, 30, home);
            roll(&mut ui, 12, home);
            let (p, b, a) = on(&ui, 0.62, 0.58, &|a| matches!(a, Act::Open(p) if *p == first));
            roll(&mut ui, 25, p);
            click!(b, a, p);
            ui.go(View { page: Page::Viewer, clip: Some(first.clone()) });
            ready(&mut ui);
            ui.view_time = Instant::now();
            // The second click starts the clip.
            roll(&mut ui, 11, p);
            click!(b, Act::Play, p);
            play.set(Some(0.0));
            roll(&mut ui, 34, p);
            let tab = r(110.0, 7.0, 80.0, 30.0);
            let p = (tab.x + tab.w * 0.56, tab.y + tab.h * 0.6);
            roll(&mut ui, 21, p);
            click!(tab, Act::Nothing, p);
            play.set(None);
            ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
            ready(&mut ui);
            ui.drag_pos = None;
            let len = ui.length();
            ui.set_pieces(&[(0.0, len)]);
            roll(&mut ui, 9, p);
            // Both ends of the clip.
            for (which, to, move_, pull) in [(Act::TrimA, 7.2, 25, 34), (Act::TrimB, 11.2, 23, 27)] {
                let (p, b, a) = on(&ui, 0.5, 0.55, &|a| *a == which);
                roll(&mut ui, move_, p);
                roll(&mut ui, 4, p);
                ui.down = Some((a, b, p.0, p.1));
                roll(&mut ui, 3, p);
                let w = ui.wave_box;
                let p = (w.x + w.w * (to / len) as f32, p.1 + 5.0);
                roll(&mut ui, pull, p);
                roll(&mut ui, 5, p);
                (ui.down, ui.drag_pos) = (None, None);
            }
            // Look at the result.
            let (p, b, a) = on(&ui, 0.55, 0.5, &|a| *a == Act::Play);
            roll(&mut ui, 24, p);
            click!(b, a, p);
            play.set(Some(ui.ends().0));
            roll(&mut ui, 54, p);
            let b = ui.save_at;
            let p = (b.x + b.w * 0.45, b.y + b.h * 0.6);
            roll(&mut ui, 26, p);
            click!(b, Act::SaveMenu, p);
            ui.act(Act::SaveMenu);
            roll(&mut ui, 9, p);
            let (p, b, a) = on(&ui, 0.42, 0.55, &|a| *a == Act::SaveCut(false));
            roll(&mut ui, 13, p);
            click!(b, a, p);
            play.set(None);
            (ui.menu, ui.drag_pos) = (None, None);
            ui.act(Act::SaveCut(false));
            let t = Instant::now();
            while ui.view.clip.as_ref() == Some(&first) && t.elapsed().as_secs() < 10 {
                wait(&mut ui, 4);
            }
            let new = ui.view.clip.clone().unwrap();
            assert!(new != first, "the cut is a new clip: {:?}", ui.note.as_ref().map(|n| &n.0));
            ready(&mut ui);
            let t = Instant::now();
            while !ui.imgs.contains_key(&new) && t.elapsed().as_secs() < 5 {
                ui.ask_thumb(&new, false);
                ui.send_wants();
                wait(&mut ui, 20);
            }
            roll(&mut ui, 40, p);
            // The library is again as it was, so the film can start from the beginning.
            let (p, b, _) = on(&ui, 0.52, 0.55, &|a| *a == Act::Go(Page::Library));
            roll(&mut ui, 27, p);
            click!(b, Act::Nothing, p);
            ui.clips.retain(|c| c.path != new);
            ui.go(View { page: Page::Library, clip: None });
            roll(&mut ui, 8, p);
            roll(&mut ui, 26, home);
            roll(&mut ui, 20, home);
            roll(&mut ui, (-count.get()).rem_euclid(QUARTER) as usize, home);
            ui.player = None;
            std::fs::remove_file(new).unwrap();
            std::fs::write(out.join("film/mouse.txt"), log).unwrap();
            println!("{n} pictures");
        }
    }

    #[test]
    #[ignore]
    fn sound_menu() {
        unsafe {
            // A folder with one clip that has separate sounds.
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            Settings { folder: dir, ..Default::default() }.save().unwrap();
            let h = create().expect("window");
            let ui = &mut *UI;
            let _ = SetWindowPos(h, None, 0, 0, 1200, 800, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            ui.paint();
            pump(800);
            let first = ui.clips[0].path.clone();
            ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
            let t = Instant::now();
            while t.elapsed().as_secs() < 5 && (ui.has.len() != 3 || ui.length() < 1.0 || ui.pieces.is_empty()) {
                pump(50);
            }
            assert_eq!(ui.has, ["Game", "My program", "Microphone"]);
            assert!(!ui.is_changed());
            settle();
            click(h, |a| *a == Act::SoundMenu);
            settle();
            // The voice goes off, and the menu stays.
            click(h, |a| *a == Act::PartOff(1));
            assert!(ui.menu.is_some() && ui.sound().parts == [1.0, 0.0, 1.0, 1.0, 1.0] && ui.is_changed());
            let q = place(|a| *a == Act::PartLevel(0));
            mouse(h, WM_LBUTTONDOWN, q.x + 9.0 + (q.w - 18.0) * 0.25, q.y + 17.0);
            mouse(h, WM_MOUSEMOVE, q.x + 9.0 + (q.w - 18.0) * 0.5, q.y + 17.0);
            mouse(h, WM_LBUTTONUP, q.x + 9.0 + (q.w - 18.0) * 0.5, q.y + 17.0);
            assert!(ui.menu.is_some() && ui.sound().parts == [0.5, 0.0, 1.0, 1.0, 1.0], "{:?}", ui.sound());
            // To the left end: off. The icon brings it back.
            mouse(h, WM_LBUTTONDOWN, q.x + 9.0, q.y + 17.0);
            mouse(h, WM_LBUTTONUP, q.x + 9.0, q.y + 17.0);
            assert_eq!(ui.sound().parts, [0.0, 0.0, 1.0, 1.0, 1.0]);
            click(h, |a| *a == Act::PartOff(0));
            click(h, |a| *a == Act::PartOff(1));
            assert!(!ui.is_changed());
            click(h, |a| *a == Act::PartOff(1));
            click(h, |a| *a == Act::CloseMenu);
            settle();
            assert!(ui.menu.is_none());
            // For Discord: the icon fills, then it shows the check mark.
            click(h, |a| matches!(a, Act::Discord(_)));
            assert!(ui.sharing.is_some());
            let (t, mut steps) = (Instant::now(), vec![]);
            while t.elapsed().as_secs() < 20 && ui.sharing.is_some() {
                steps.push(ui.sharing.as_ref().unwrap().1);
                pump(20);
                ui.paint();
            }
            assert!(ui.shared.is_some() && ui.note.is_none());
            println!("for Discord after {} ms, {:?}", t.elapsed().as_millis(), steps);
            let copies = std::fs::read_dir(std::env::temp_dir().join("OpenClip")).unwrap().flatten().map(|f| f.path().join("OpenClip sounds.mp4"));
            let small = copies.filter(|f| f.exists()).last().unwrap();
            assert!(std::fs::metadata(&small).unwrap().len() < 20_000_000 && crate::cut::parts(&small).0.is_empty());
            pump(2000);
            settle();
            // Save it as a new clip: only two sounds are left.
            click(h, |a| *a == Act::SaveMenu);
            settle();
            click(h, |a| *a == Act::SaveCut(false));
            let t = Instant::now();
            while t.elapsed().as_secs() < 10 && (ui.saving || ui.view.clip.as_ref() == Some(&first)) {
                pump(50);
            }
            let new = ui.view.clip.clone().unwrap();
            assert_ne!(new, first);
            pump(500);
            assert_eq!(ui.has, ["Game", "Microphone"]);
            assert_eq!(crate::cut::parts(&new).0, ui.has);
            let _ = DestroyWindow(h);
            std::fs::remove_file(&new).unwrap();
        }
    }

    /// The window waits for a cut or a copy before it closes. Hidden window.
    #[test]
    #[ignore]
    fn close_waits() {
        unsafe {
            Settings { folder: std::env::temp_dir().join("openclip-no-clips"), ..Default::default() }.save().unwrap();
            let h = create().expect("window");
            let ui = &mut *UI;
            ui.sharing = Some((PathBuf::from("a.mp4"), 0.5));
            let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
            pump(100);
            assert!(IsWindow(h).as_bool() && ui.closing);
            // The user opens it again, and closes it again.
            SendMessageW(h, WM_SHOWWINDOW, WPARAM(1), LPARAM(0));
            assert!(!ui.closing);
            ui.worker_results();
            SendMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
            assert!(ui.closing);
            ui.sharing = None;
            ui.worker_results();
            pump(100);
            assert!(!IsWindow(h).as_bool());

            // Favorites that nobody can read now: they stay in the file, and no clip goes away.
            let file = Settings::favorites_path();
            std::fs::write(&file, "C:\\a.mp4\r\nC:\\b.mp4").unwrap();
            let held = std::os::windows::fs::OpenOptionsExt::share_mode(&mut std::fs::File::options(), 0).read(true).open(&file).unwrap();
            let h = create().expect("window");
            let ui = &mut *UI;
            assert!(ui.favs_unread);
            ui.act(Act::Limit(20));
            assert!(ui.s.limit_gb == 0 && ui.note.as_ref().unwrap().2);
            ui.act(Act::Fav("C:\\c.mp4".into()));
            assert!(ui.favs.is_empty() && ui.note.as_ref().unwrap().2);
            // A new name would take the star away.
            let clip = std::env::temp_dir().join("openclip rename test.mp4");
            std::fs::write(&clip, "x").unwrap();
            ui.view.clip = Some(clip.clone());
            ui.rename("other");
            assert!(clip.exists() && ui.note.as_ref().unwrap().2);
            std::fs::remove_file(&clip).unwrap();
            ui.view.clip = None;
            drop(held);
            assert_eq!(settings::read_text(&file).unwrap(), "C:\\a.mp4\r\nC:\\b.mp4");
            ui.act(Act::Fav("C:\\c.mp4".into()));
            assert_eq!(settings::read_text(&file).unwrap().lines().count(), 3);
            // The file can be read, but not written: the star and the setting go back.
            let hold = |p: &Path| std::os::windows::fs::OpenOptionsExt::share_mode(&mut std::fs::File::options(), 1).read(true).open(p).unwrap();
            let held = (hold(&file), hold(&Settings::path()));
            ui.act(Act::Fav("C:\\d.mp4".into()));
            assert!(ui.favs.len() == 3 && ui.note.as_ref().unwrap().2);
            ui.note = None;
            let was = ui.s.clone();
            ui.act(Act::Mic);
            assert!(ui.s == was && Settings::load() == was && ui.note.as_ref().unwrap().2);
            // A slider changes the value before it is saved.
            ui.s.volume = 7;
            let n = std::mem::replace(&mut ui.s, Settings::load());
            ui.apply(n);
            assert!(ui.s == was);
            drop(held);
            ui.act(Act::Mic);
            assert!(ui.s != was && Settings::load() == ui.s);
            std::fs::remove_file(&file).unwrap();
            // The window comes back for a cut that has hidden pictures.
            if let Ok(f) = std::env::var("OPENCLIP_TEST_HIDES") {
                assert!(crate::cut::hides(Path::new(&f)));
                (ui.closing, ui.saving) = (true, true);
                ui.tell.send(Done::Cut("C:\\old.mp4".into(), Some(f.into()), false)).unwrap();
                ui.worker_results();
                pump(100);
                assert!(IsWindow(h).as_bool() && !ui.closing);
                println!("{:?}", ui.note.as_ref().unwrap().0);
            }
        }
    }

    /// The own games in the settings, with a hidden window.
    #[test]
    #[ignore]
    fn missing_games() {
        unsafe {
            Settings { folder: std::env::temp_dir().join("openclip-no-clips"), ..Default::default() }.save().unwrap();
            let h = create().expect("window");
            let ui = &mut *UI;
            let _ = SetWindowPos(h, None, 0, 0, 1200, 1500, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            click(h, |a| *a == Act::Go(Page::Settings));
            // Add, a new name, the same one again, an empty name, remove.
            settle();
            click(h, |a| *a == Act::GameMenu);
            println!("open programs: {:#?}", ui.programs);
            ui.menu = None;
            for _ in 0..2 {
                ui.act(Act::GameAdd("C:\\Fun\\fun.exe".into(), "Fun".into()));
            }
            ui.act(Act::GameAdd("C:\\Two\\two.exe".into(), "Two".into()));
            settle();
            for (t, want) in [("Fun = 2 | x", "Fun = 2 | x"), (" ", "Fun = 2 | x")] {
                click(h, |a| *a == Act::GameName(0));
                let t = wide(t);
                let _ = SetWindowTextW(ui.field.expect("field").0, PCWSTR(t.as_ptr()));
                ui.close_field(true);
                assert_eq!(Settings::load().games, [("C:\\Fun\\fun.exe".to_string(), want.to_string()), ("C:\\Two\\two.exe".into(), "Two".into())]);
            }
            click(h, |a| *a == Act::GameGone(0));
            settle();
            assert_eq!(Settings::load().games, [("C:\\Two\\two.exe".to_string(), "Two".to_string())]);
            let _ = std::fs::remove_file(Settings::path());
        }
    }

    /// The programs with their own sound track in the settings, with a hidden window.
    #[test]
    #[ignore]
    fn sound_tracks() {
        unsafe {
            Settings { folder: std::env::temp_dir().join("openclip-no-clips"), ..Default::default() }.save().unwrap();
            no_recorder();
            let h = create().expect("window");
            let ui = &mut *UI;
            let _ = SetWindowPos(h, None, 0, 0, 1200, 1500, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            click(h, |a| *a == Act::Go(Page::Settings));
            settle();
            assert!(!ui.hits.iter().any(|x| x.1 == Act::ProgramMenu) && ui.hits.iter().any(|x| x.1 == Act::DeviceMenu(false)));
            click(h, |a| *a == Act::ByHand(1));
            settle();
            assert!(Settings::load().by_hand && Settings::load().wish().programs.is_empty());
            assert!(!ui.hits.iter().any(|x| x.1 == Act::DeviceMenu(false)));
            click(h, |a| *a == Act::ProgramMenu);
            println!("open programs: {:#?}", ui.programs);
            ui.menu = None;
            // The same file in another folder is the same program. The fifth one has no place.
            for n in ["C:\\One\\one.exe", "D:\\Two\\ONE.exe", "C:\\two.exe", "C:\\three.exe", "C:\\four.exe", "C:\\five.exe"] {
                ui.act(Act::ProgramAdd(n.into(), "Name | x".into()));
            }
            settle();
            assert!(!ui.hits.iter().any(|x| x.1 == Act::ProgramMenu));
            let files = || Settings::load().wish().programs.iter().map(|p| p.0.clone()).collect::<Vec<_>>();
            assert_eq!(files(), ["one.exe", "two.exe", "three.exe", "four.exe"]);
            assert_eq!(Settings::load().programs[0].1, "Name | x");
            click(h, |a| *a == Act::ProgramGone(1));
            settle();
            assert_eq!(files(), ["one.exe", "three.exe", "four.exe"]);
            // Automatic again. The list stays for the next time.
            click(h, |a| *a == Act::ByHand(0));
            settle();
            assert!(files().is_empty() && Settings::load().programs.len() == 3 && !ui.hits.iter().any(|x| x.1 == Act::ProgramGone(0)));
            click(h, |a| *a == Act::Desktop);
            settle();
            assert!(!ui.hits.iter().any(|x| x.1 == Act::ByHand(1)));
            let _ = std::fs::remove_file(Settings::path());
        }
    }

    /// The test must not send anything to the OpenClip that runs on this computer.
    unsafe fn no_recorder() {
        let f = CreateWindowExW(Default::default(), w!("STATIC"), None, Default::default(), 0, 0, 0, 0, HWND_MESSAGE, None, None, None).unwrap();
        FAKE.with(|x| x.set(Some(f.0 as isize)));
    }

    /// Clips that Windows cannot play, in OPENCLIP_TEST_CLIPS next to a good one with the name "good". The library shows
    /// the good one, and the editor says what is wrong.
    #[test]
    #[ignore]
    fn cannot_play() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            Settings { folder: dir.clone(), volume: 0, ..Default::default() }.save().unwrap();
            no_recorder();
            let h = create().expect("window");
            let ui = &mut *UI;
            let _ = SetWindowPos(h, None, 0, 0, 1200, 800, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            let shot = |name: &str| {
                let Ok(out) = std::env::var("OPENCLIP_SHOTS") else { return };
                let ui = &mut *UI;
                let g = &*(&ui.g as *const Gfx);
                let (bmp, s) = g.offscreen(ui.w as u32, ui.h as u32, 1.0).unwrap();
                s.rt.BeginDraw();
                ui.draw(&s.canvas(g));
                s.rt.EndDraw(None, None).unwrap();
                g.save_png(&bmp, &PathBuf::from(&out).join(name)).unwrap();
            };
            for _ in 0..60 {
                pump(20);
                ui.paint();
            }
            shot("library.png");
            let mut list: Vec<PathBuf> = ui.clips.iter().map(|c| c.path.clone()).collect();
            list.sort_by_key(|p| p.file_stem().unwrap() == "good");
            assert!(list.len() > 1);
            for p in list {
                let good = p.file_stem().unwrap() == "good";
                let t = Instant::now();
                ui.go(View { page: Page::Editor, clip: Some(p.clone()) });
                for _ in 0..40 {
                    pump(20);
                    ui.paint();
                }
                println!("{p:?} {} ms", t.elapsed().as_millis());
                assert_eq!(ui.player.is_some(), good, "{p:?}");
                assert!(ui.player.as_ref().map_or(true, |p| p.frame.is_some()));
                shot(&format!("editor {}.png", p.file_stem().unwrap().to_string_lossy()));
                ui.go(View { page: Page::Library, clip: None });
                pump(50);
            }
        }
    }

    /// Split the first clip of OPENCLIP_TEST_CLIPS, remove a part in the middle, put it back, play over it and save.
    /// It needs 8 s or more, and no sound. With OPENCLIP_SHOTS, it makes pictures.
    #[test]
    #[ignore]
    fn cut_out_parts() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            Settings { folder: dir.clone(), volume: 0, ..Default::default() }.save().unwrap();
            no_recorder();
            let h = create().expect("window");
            let ui = &mut *UI;
            let _ = SetWindowPos(h, None, 0, 0, 1200, 800, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            let first = ui.clips[0].path.clone();
            let n = ui.clips.len();
            ui.go(View { page: Page::Editor, clip: Some(first.clone()) });
            let t = Instant::now();
            while !(ui.length() > 0.0 && ui.player.as_ref().unwrap().frame.is_some() && ui.strip.iter().all(|s| s.1.is_some())) && t.elapsed().as_secs() < 10 {
                pump(20);
                ui.paint();
            }
            settle();
            let len = ui.length();
            assert!(len > 8.0);
            let shot = |name: &str| {
                let Ok(out) = std::env::var("OPENCLIP_SHOTS") else { return };
                let ui = &mut *UI;
                let was = (ui.w, ui.h, ui.mo.still);
                ui.mo.still = true;
                for (w, h) in [MIN, WIN, (1920.0, 1040.0)] {
                    (ui.w, ui.h) = (w, h);
                    let g = &*(&ui.g as *const Gfx);
                    let (bmp, s) = g.offscreen(w as u32, h as u32, 1.0).unwrap();
                    for _ in 0..2 {
                        s.rt.BeginDraw();
                        ui.draw(&s.canvas(g));
                        s.rt.EndDraw(None, None).unwrap();
                    }
                    g.save_png(&bmp, &PathBuf::from(&out).join(format!("{name}-{w}.png"))).unwrap();
                }
                (ui.w, ui.h, ui.mo.still) = was;
                ui.paint();
            };
            let to = |s: f64| {
                let q = place(|a| *a == Act::Seek);
                let x = q.x + q.w * (s / len) as f32;
                // Above the line of the loudness.
                mouse(h, WM_LBUTTONDOWN, x, q.y + 4.0);
                mouse(h, WM_LBUTTONUP, x, q.y + 4.0);
                let t = Instant::now();
                while (*UI).player.as_ref().unwrap().seeking() && t.elapsed().as_secs() < 5 {
                    pump(10);
                }
                assert!(((*UI).position().0 - s).abs() < 0.05, "at {}, not {s}", (*UI).position().0);
                settle();
            };
            let key = |k: VIRTUAL_KEY| {
                SendMessageW(h, WM_KEYDOWN, WPARAM(k.0 as usize), LPARAM(0));
                settle();
            };
            let is = |v: &[(f64, f64)]| {
                let k = (*UI).kept();
                assert!(k.len() == v.len() && k.iter().zip(v).all(|(a, b)| (a.0 - b.0).abs() < 0.05 && (a.1 - b.1).abs() < 0.05), "{k:?}, not {v:?}");
            };
            // At the start there is nothing to split.
            assert!(!ui.can_split() && !ui.hits.iter().any(|x| matches!(x.1, Act::Split | Act::PartGone | Act::PartBack)));
            // Split with the button and with the key. A split alone is no change.
            to(3.0);
            click(h, |a| *a == Act::Split);
            settle();
            is(&[(0.0, len)]);
            assert!(!ui.is_cut() && ui.pieces.len() == 2);
            // The same place again: nothing.
            key(VK_S);
            assert_eq!(ui.pieces.len(), 2);
            to(6.0);
            key(VK_S);
            assert_eq!(ui.pieces.len(), 3);
            to(4.0);
            shot("1-split");
            click(h, |a| *a == Act::PartGone);
            settle();
            is(&[(0.0, 3.0), (6.0, len)]);
            assert!(ui.is_cut() && first.exists() && ui.confirm.is_none());
            shot("2-removed");
            // Put it back with the button, remove it with the key, then Ctrl+Z and again.
            click(h, |a| *a == Act::PartBack);
            is(&[(0.0, len)]);
            settle();
            key(VK_DELETE);
            is(&[(0.0, 3.0), (6.0, len)]);
            ui.act(Act::StepBack);
            is(&[(0.0, len)]);
            key(VK_DELETE);
            // The first part goes too: only the last one is left, and that one must stay.
            to(1.0);
            key(VK_DELETE);
            is(&[(6.0, len)]);
            to(7.0);
            key(VK_DELETE);
            is(&[(6.0, len)]);
            assert!(first.exists() && ui.confirm.is_none());
            ui.act(Act::StepBack);
            is(&[(0.0, 3.0), (6.0, len)]);
            // Pull an end of a part: `to` is a second, with the mouse button still down when `hold`.
            let pull = |a: Act, to: f64, hold: bool| {
                let u = &*UI;
                let (b, q, y) = (place(|x| *x == a), u.wave_box, u.wave_box.y + 20.0);
                let from = b.x + b.w / 2.0;
                let (i, end) = u.end_of(&a).unwrap();
                let p = u.pieces[i];
                let was = if end { p.b } else { p.a };
                let wide = u.seen.1 - u.seen.0;
                let x = |s: f64| from + q.w * ((s - was) / len / wide) as f32;
                mouse(h, WM_MOUSEMOVE, from, y);
                mouse(h, WM_LBUTTONDOWN, from, y);
                // The end does not jump to the mouse.
                let now = (&(*UI).pieces)[i];
                assert!((now.a - p.a).abs() < 0.02 && (now.b - p.b).abs() < 0.02, "the end jumps: {p:?} {now:?}");
                for i in 1..=10 {
                    mouse(h, WM_MOUSEMOVE, x(was + (to - was) * i as f64 / 10.0), y);
                    pump(4);
                }
                if !hold {
                    mouse(h, WM_LBUTTONUP, x(to), y);
                    settle();
                }
            };
            // The inner ends: the hole becomes larger and smaller, and closes at the next part.
            to(8.0);
            pull(Act::End(0, true), 2.0, true);
            shot("5-pull");
            mouse(h, WM_LBUTTONUP, ui.mouse.0, ui.mouse.1);
            settle();
            is(&[(0.0, 2.0), (6.0, len)]);
            pull(Act::End(1, false), 4.5, false);
            is(&[(0.0, 2.0), (4.5, len)]);
            pull(Act::End(1, false), 1.0, false);
            is(&[(0.0, len)]);
            assert_eq!(ui.pieces.len(), 2);
            // A new clip that cannot be saved: nothing in the editor is different, and Ctrl+Z still works.
            let was = ui.steps.len();
            ui.tell.send(Done::Cut(first.clone(), None, false)).unwrap();
            ui.worker_results();
            assert!(was > 0 && ui.steps.len() == was && ui.pieces.len() == 2);
            // Two parts that touch: each side can be pulled away again.
            shot("6-touch");
            pull(Act::End(0, true), 1.0, false);
            is(&[(0.0, 1.0), (2.0, len)]);
            // It holds on to the place of the playhead, here a little beside it.
            to(5.0);
            pull(Act::End(1, false), 5.0 + len * 4.0 / ui.wave_box.w as f64, false);
            assert!((ui.pieces[1].a - 5.0).abs() < 0.02, "{:?}", ui.pieces);
            // The outer end stops before its own start.
            pull(Act::TrimB, 1.0, false);
            assert!((ui.pieces[1].b - ui.pieces[1].a - LEAST).abs() < 0.001, "{:?}", ui.pieces);
            for _ in 0..6 {
                ui.act(Act::StepBack);
            }
            settle();
            is(&[(0.0, 3.0), (6.0, len)]);
            // The wheel over the timeline: larger, and the place under the mouse stays there.
            let q = ui.wave_box;
            let x = q.x + q.w * 0.5;
            let before = ui.time_at(q, x);
            mouse(h, WM_MOUSEMOVE, x, q.y + 20.0);
            for _ in 0..6 {
                SendMessageW(h, WM_MOUSEWHEEL, WPARAM(120 << 16), LPARAM(0));
            }
            settle();
            let wide = ui.seen.1 - ui.seen.0;
            println!("zoom: {:.2} of the clip, the place moved {:.4} s", wide, ui.time_at(q, x) - before);
            assert!(wide < 0.3 && (ui.time_at(q, x) - before).abs() < 0.01);
            shot("7-zoom");
            // Zoomed in, the same move is a smaller step.
            pull(Act::End(1, false), 6.25, false);
            is(&[(0.0, 3.0), (6.25, len)]);
            ui.act(Act::StepBack);
            // The line below goes along the clip, and the playhead comes back into the picture.
            let p = place(|a| *a == Act::Pan);
            mouse(h, WM_LBUTTONDOWN, p.x + p.w * 0.95, p.y + 3.0);
            mouse(h, WM_LBUTTONUP, p.x + p.w * 0.95, p.y + 3.0);
            settle();
            assert!(ui.seen.1 > 0.99);
            ui.act(Act::Play);
            for _ in 0..10 {
                pump(20);
                ui.paint();
            }
            ui.act(Act::Play);
            settle();
            let f = ui.position().0 / len;
            assert!(f >= ui.seen.0 && f <= ui.seen.1, "{f} seen {:?} look {:?} playing {}", ui.seen, ui.look, ui.playing());
            for _ in 0..12 {
                SendMessageW(h, WM_MOUSEWHEEL, WPARAM((-120i16 as u16 as usize) << 16), LPARAM(0));
            }
            settle();
            assert_eq!(ui.look, (0.0, 1.0));
            // One picture on and one back, and each one is another picture.
            to(5.0);
            let look = || (*UI).player.as_ref().unwrap().frame.as_ref().unwrap().px.clone();
            let (from, start) = (ui.position().0, look());
            let mut last = start.clone();
            assert!(ui.one > 0.005);
            for i in 1..=5 {
                ui.next_picture(true);
                settle();
                let t = Instant::now();
                while ui.player.as_ref().unwrap().seeking() && t.elapsed().as_secs() < 5 {
                    pump(10);
                }
                let now = look();
                assert!(now != last && (ui.position().0 - from - i as f64 * ui.one).abs() < ui.one, "picture {i}: {} from {from}, one {}, same {}", ui.position().0, ui.one, now == last);
                last = now;
            }
            for _ in 0..5 {
                ui.next_picture(false);
                settle();
                let t = Instant::now();
                while ui.player.as_ref().unwrap().seeking() && t.elapsed().as_secs() < 5 {
                    pump(10);
                }
            }
            assert!(look() == start);
            // Play: the part in the middle is not there.
            to(2.4);
            ui.act(Act::Play);
            let (t, mut inside, mut jump) = (Instant::now(), 0, None);
            let mut was = 0.0;
            while t.elapsed().as_secs() < 8 && ui.position().0 < 6.8 {
                pump(4);
                ui.paint();
                let at = ui.position().0;
                inside += (at > 3.06 && at < 5.94) as u32;
                if at > 5.9 && was < 5.9 {
                    jump = Some((was, at, t.elapsed().as_millis()));
                }
                was = at;
            }
            println!("jump {jump:?}, {inside} times inside, at {:.2} after {} ms", ui.position().0, t.elapsed().as_millis());
            assert!(ui.position().0 >= 6.8 && inside == 0);
            ui.act(Act::Play);
            settle();
            // The dust, and the rest that grows.
            shot("3-played");
            if std::env::var("OPENCLIP_SHOTS").is_ok() {
                ui.cut_off();
                for i in 0..5 {
                    ui.mo.fixed = Some(0.15);
                    let g = &*(&ui.g as *const Gfx);
                    let (bmp, s) = g.offscreen(ui.w as u32, ui.h as u32, 1.0).unwrap();
                    s.rt.BeginDraw();
                    ui.draw(&s.canvas(g));
                    s.rt.EndDraw(None, None).unwrap();
                    g.save_png(&bmp, &PathBuf::from(std::env::var("OPENCLIP_SHOTS").unwrap()).join(format!("4-dust-{i}.png"))).unwrap();
                }
                ui.mo.fixed = None;
                settle();
            }
            // Save as a new clip.
            click(h, |a| *a == Act::SaveMenu);
            settle();
            click(h, |a| *a == Act::SaveCut(false));
            assert!(ui.saving);
            let t = Instant::now();
            while ui.saving && t.elapsed().as_secs() < 20 {
                pump(10);
                ui.paint();
            }
            println!("saved after {} ms: {:?}", t.elapsed().as_millis(), ui.note.as_ref().map(|n| &n.0));
            settle();
            assert!(ui.clips.len() == n + 1 && ui.pieces.len() < 2 && ui.steps.is_empty());
            let new = ui.clips.iter().map(|c| c.path.clone()).find(|p| *p != first && p.file_name().unwrap().to_string_lossy().contains(" cut")).expect("new clip");
            let got = media::seconds(&new).unwrap();
            assert!((got - (len - 3.0)).abs() < 0.1, "{got} of {len}");
            std::fs::remove_file(new).unwrap();
        }
    }

    /// Click through the whole program in a hidden window. Set OPENCLIP_TEST_CLIPS to a folder
    /// with copies of clips: the test cuts and renames files in it.
    #[test]
    #[ignore]
    fn click_through() {
        unsafe {
            let dir = PathBuf::from(std::env::var("OPENCLIP_TEST_CLIPS").expect("OPENCLIP_TEST_CLIPS"));
            let s = Settings { folder: dir.clone(), ..Default::default() };
            s.save().unwrap();
            no_recorder();
            let h = create().expect("window");
            let ui = &mut *UI;
            assert!(!IsWindowVisible(h).as_bool());
            // Tall enough for all settings.
            let _ = SetWindowPos(h, None, 0, 0, 1200, 1500, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            ui.paint();
            pump(1500);
            let n = ui.clips.len();
            assert!(n > 0 && !ui.imgs.is_empty(), "thumbnails");

            // Settings: each click must reach the file.
            click(h, |a| *a == Act::Go(Page::Settings));
            assert_eq!(ui.view.page, Page::Settings);
            click(h, |a| *a == Act::Length(0, 60));
            // An own length: typed, too long, without a meaning.
            for (t, want) in [("1:15", 75), ("20 min", 600), ("x", 600), ("45", 45)] {
                click(h, |a| *a == Act::Length(0, 0));
                let t = wide(t);
                let _ = SetWindowTextW(ui.field.expect("field").0, PCWSTR(t.as_ptr()));
                ui.close_field(true);
                assert_eq!(Settings::load().clip_seconds, want);
                settle();
            }
            // The slider, then the arrow keys. Esc takes nothing.
            click(h, |a| *a == Act::Length(0, 0));
            settle();
            let q = place(|a| *a == Act::Span(0));
            for (x, want) in [(q.right() - 9.0, 600), (q.x + 9.0, 5)] {
                mouse(h, WM_LBUTTONDOWN, x, q.y + 17.0);
                mouse(h, WM_LBUTTONUP, x, q.y + 17.0);
                assert_eq!((ui.ink.seconds, String::from_utf16_lossy(&ui.ink.text)), (want, length_short(want)));
            }
            let e = ui.field.expect("the slider keeps the field open").0;
            let press = |k: VIRTUAL_KEY| handle(h, &MSG { hwnd: e, message: WM_KEYDOWN, wParam: WPARAM(k.0 as usize), ..Default::default() });
            press(VK_UP);
            assert_eq!(ui.ink.seconds, 10);
            press(VK_ESCAPE);
            assert!(ui.field.is_none() && Settings::load().clip_seconds == 45);
            settle();
            click(h, |a| *a == Act::Length(0, 60));
            // One more key, with its own length. Then a third one that goes away again.
            click(h, |a| *a == Act::KeyAdd);
            settle();
            click(h, |a| *a == Act::Length(1, 15));
            click(h, |a| *a == Act::KeyAdd);
            settle();
            assert_eq!(Settings::load().keys().iter().map(|k| (k.vk, k.seconds)).collect::<Vec<_>>(), [(0x77, 60), (0x78, 15), (0x79, 120)]);
            click(h, |a| *a == Act::KeyGone(2));
            settle();
            click(h, |a| *a == Act::Hotkey(1));
            SendMessageW(h, WM_KEYDOWN, WPARAM(0x41), LPARAM(0));
            assert_eq!(Settings::load().more, [settings::Key { vk: 0x41, mods: 0, seconds: 15 }]);
            click(h, |a| *a == Act::Fps(30));
            click(h, |a| *a == Act::Height(720));
            click(h, |a| *a == Act::Stretch(1));
            assert!(Settings::load().stretch);
            settle();
            click(h, |a| *a == Act::Stretch(0));
            assert!(!Settings::load().stretch);
            click(h, |a| *a == Act::Mic);
            // The new screen, the sound devices, and the rest of the choices.
            let all = screens::list();
            assert_eq!(ui.screens, all);
            for q in &all {
                click(h, |a| *a == Act::Screen(q.id.clone()));
                assert_eq!(Settings::load().screen, q.id);
            }
            click(h, |a| *a == Act::ScreenAuto);
            assert_eq!(Settings::load().screen, "");
            click(h, |a| *a == Act::ScreenAuto);
            assert!(all.is_empty() || Settings::load().screen == all.iter().find(|q| (q.at.0, q.at.1) == (0, 0)).unwrap().id);
            click(h, |a| *a == Act::ScreenAuto);
            let t = Instant::now();
            while ui.devices.is_none() && t.elapsed().as_secs() < 5 {
                pump(20);
            }
            let found = ui.devices.clone().expect("devices");
            println!("devices: {found:#?}");
            for mic in [false, true] {
                for id in found[mic as usize].iter().map(|d| d.0.clone()).take(2).chain([String::new()]) {
                    settle();
                    click(h, |a| *a == Act::DeviceMenu(mic));
                    settle();
                    click(h, |a| *a == Act::Device(mic, id.clone()));
                    let f = Settings::load();
                    assert_eq!(if mic { f.mic_device } else { f.sound_device }, id);
                }
            }
            // The video encoders: each one, then automatic.
            let all = ui.encoders.clone().expect("encoders");
            for i in (0..3).filter(|i| *i > 0 && !all[*i].0.is_empty()).chain([0]) {
                click(h, |a| *a == Act::Format(i as u32));
                assert_eq!(Settings::load().format, i as u32);
                settle();
            }
            let found = all[0].0.clone();
            assert!(found.iter().any(|n| n == crate::encoder::PROCESSOR), "{found:?}");
            for n in found.into_iter().chain([String::new()]) {
                settle();
                click(h, |a| *a == Act::EncoderMenu);
                settle();
                click(h, |a| *a == Act::Encoder(n.clone()));
                assert_eq!(Settings::load().encoder, n);
            }
            settle();
            click(h, |a| *a == Act::Disk(1));
            click(h, |a| *a == Act::Corner(3));
            click(h, |a| *a == Act::Date(1));
            click(h, |a| *a == Act::Folders);
            click(h, |a| *a == Act::OnlyGame);
            click(h, |a| *a == Act::WhileGame);
            let f = Settings::load();
            assert!(f.only_game && f.while_game);
            assert_eq!((f.disk, f.corner, f.date, f.folders, f.discord), (true, 3, 1, true, false));
            // A mouse button as a key. It must not go back in the views.
            click(h, |a| *a == Act::Hotkey(1));
            SendMessageW(h, WM_XBUTTONDOWN, WPARAM(1 << 16), LPARAM(0));
            SendMessageW(h, WM_XBUTTONUP, WPARAM(1 << 16), LPARAM(0));
            assert_eq!((Settings::load().more[0].name().as_str(), ui.view.page), ("Mouse 4", Page::Settings));
            click(h, |a| *a == Act::Hotkey(1));
            SendMessageW(h, WM_KEYDOWN, WPARAM(0x41), LPARAM(0));
            // The technical values and back.
            click(h, |a| *a == Act::Go(Page::Values));
            settle();
            ui.refresh();
            click(h, |a| *a == Act::Back);
            assert_eq!(ui.view.page, Page::Settings);
            settle();
            click(h, |a| *a == Act::Popup);
            click(h, |a| *a == Act::Sound);
            click(h, |a| *a == Act::Hotkey(0));
            SendMessageW(h, WM_KEYDOWN, WPARAM(0x79), LPARAM(0)); // F10
            let q = place(|a| *a == Act::Bitrate);
            mouse(h, WM_LBUTTONDOWN, q.x + 60.0, q.y + 15.0);
            mouse(h, WM_MOUSEMOVE, q.right() - 1.0, q.y + 15.0);
            mouse(h, WM_LBUTTONUP, q.right() - 1.0, q.y + 15.0);
            // The arrow keys go from stop to stop, also from a value between two stops.
            ui.focus = Some(Act::Bitrate);
            for (from, k, want) in [(200, VK_RIGHT, 200), (200, VK_LEFT, 170), (9, VK_LEFT, 8), (9, VK_RIGHT, 10), (1, VK_LEFT, 1), (170, VK_RIGHT, 200)] {
                ui.apply(Settings { bitrate: from, ..Settings::load() });
                SendMessageW(h, WM_KEYDOWN, WPARAM(k.0 as usize), LPARAM(0));
                assert_eq!(Settings::load().bitrate, want);
            }
            // The loudness of the microphone: to the end, and near the middle it is exactly 100 %.
            settle();
            let q = place(|a| *a == Act::MicVolume);
            for (to, want) in [(q.right() - 1.0, 200), (q.x + q.w / 2.0 + 1.0, 100), (q.x + 9.0 + (q.w - 18.0) * 0.75, 150)] {
                mouse(h, WM_LBUTTONDOWN, q.x + 60.0, q.y + 15.0);
                mouse(h, WM_MOUSEMOVE, to, q.y + 15.0);
                mouse(h, WM_LBUTTONUP, to, q.y + 15.0);
                assert!(Settings::load().mic_volume.abs_diff(want) < 2);
            }
            let f = Settings::load();
            assert!(!f.sound);
            assert_eq!((f.clip_seconds, f.fps, f.height, f.mic, f.popup, f.hotkey_vk, f.bitrate), (60, 30, 720, true, false, 0x79, 200));

            click(h, |a| *a == Act::Preset(1));
            // Clip names: parts on and off, and the own text.
            let name = || Settings::load().name;
            assert_eq!((Settings::load().height, Settings::load().fps, Settings::load().bitrate, name().as_str()), (1080, 60, settings::good_rate(1080, 60, 60), "{game} {date} {time}"));
            click(h, |a| *a == Act::Part(1));
            assert_eq!(name(), "{game} {time}");
            click(h, |a| *a == Act::Part(3));
            let e = ui.field.expect("field").0;
            let _ = SetWindowTextW(e, w!("My: clip"));
            assert_eq!(ui.s.name, "My clip {game} {time}");
            ui.close_field(true);
            assert_eq!(name(), "My clip {game} {time}");
            // The row must be open: before that, the next row lies over it.
            settle();
            click(h, |a| *a == Act::NameText);
            // The mouse: a click puts the caret, two clicks take a word, a drag selects.
            (*UI).paint();
            let (at, left) = (ui.ink.at, ui.ink.left);
            let y = at.y + 16.0;
            mouse(h, WM_LBUTTONDOWN, left + 1.0, y);
            mouse(h, WM_MOUSEMOVE, at.right() - 2.0, y);
            mouse(h, WM_LBUTTONUP, at.right() - 2.0, y);
            assert_eq!((ui.ink.sel, ui.ink.caret), ((0, 7), 7));
            mouse(h, WM_LBUTTONDOWN, left + 1.0, y);
            mouse(h, WM_LBUTTONUP, left + 1.0, y);
            assert_eq!((ui.ink.sel, ui.ink.caret), ((0, 0), 0));
            mouse(h, WM_LBUTTONDBLCLK, at.right() - 2.0, y);
            assert_eq!(ui.ink.sel, (3, 7));
            let _ = SetWindowTextW(ui.field.expect("field").0, w!("no"));
            ui.close_field(false);
            assert_eq!((ui.s.name.as_str(), name().as_str()), ("My clip {game} {time}", "My clip {game} {time}"));
            click(h, |a| *a == Act::Part(3));
            click(h, |a| *a == Act::Part(0));
            // The last part stays on.
            click(h, |a| *a == Act::Part(2));
            assert_eq!(name(), "{time}");

            // Back and forward: mouse buttons and keys.
            SendMessageW(h, WM_XBUTTONUP, WPARAM(1 << 16), LPARAM(0));
            assert_eq!(ui.view.page, Page::Library);
            SendMessageW(h, WM_XBUTTONUP, WPARAM(2 << 16), LPARAM(0));
            assert_eq!(ui.view.page, Page::Settings);
            click(h, |a| *a == Act::Go(Page::Library));

            // Search with the text field.
            click(h, |a| *a == Act::Search);
            let e = ui.field.expect("field").0;
            let _ = SetWindowTextW(e, w!("no such clip"));
            assert_eq!((ui.query.as_str(), ui.found().len()), ("no such clip", 0));
            click(h, |a| *a == Act::ClearSearch);
            assert_eq!(ui.found().len(), n);

            // Favorites and sorting.
            let first = ui.clips[0].path.clone();

            // The menu button of a card: the card never leaves its hover state.
            settle();
            let q = place(|a| matches!(a, Act::Open(p) if *p == first));
            mouse(h, WM_MOUSEMOVE, q.x + 30.0, q.y + 30.0);
            settle();
            assert!(!ui.hits.iter().any(|x| matches!(&x.1, Act::Fav(_) | Act::Play)), "only the menu button on a card");
            let m = place(|a| matches!(a, Act::Menu(_)));
            let up = |ui: &mut Ui| ui.mo.value(("up", first.as_os_str()));
            let (mx, my) = (m.x + 12.0, m.y + 12.0);
            for w in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
                mouse(h, w, mx, my);
                for _ in 0..12 {
                    std::thread::sleep(std::time::Duration::from_millis(8));
                    ui.paint();
                    assert!(up(ui) > 0.99, "hover {} after message {w:#x}", up(ui));
                }
            }
            assert!(ui.menu.is_some());

            // The keys of the menu. "F" makes a favorite.
            let key = |k: u32| {
                SendMessageW(h, WM_KEYDOWN, WPARAM(k as usize), LPARAM(0));
                (*UI).paint();
            };
            assert!(!ui.lines(&Menu::Clip(first.clone())).1.iter().any(|l| matches!(l, Line::Item(t, ..) if t.contains("game"))));
            ui.favs.clear();
            key(0x46);
            assert!(ui.menu.is_none() && ui.favs.contains(&first));

            // Select clips and delete them. "Cancel" deletes nothing.
            let files: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("delete {i}.mp4"))).collect();
            files.iter().for_each(|p| assert!(std::fs::copy(&first, p).unwrap() > 0));
            ui.refresh();
            settle();
            assert_eq!(ui.clips.len(), n + 3);
            // Some of them can be below the panel. The first one with Ctrl, the others with the selection.
            let q = place(|a| matches!(a, Act::Open(_)));
            for m in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                SendMessageW(h, m, WPARAM(8), LPARAM((((q.y + 40.0) * ui.scale) as isize) << 16 | ((q.x + 40.0) * ui.scale) as isize));
            }
            assert_eq!((ui.view.page, ui.picked.len()), (Page::Library, 1));
            key(VK_ESCAPE.0 as u32);
            assert!(ui.picked.is_empty());
            files.iter().for_each(|p| ui.pick(p.clone(), false));
            click(h, |a| *a == Act::DeletePicked);
            assert_eq!(ui.confirm.as_ref().map(|l| l.len()), Some(3));
            settle();
            click(h, |a| *a == Act::No);
            assert!(ui.confirm.is_none() && files.iter().all(|p| p.exists()));
            key(VK_DELETE.0 as u32);
            settle();
            click(h, |a| *a == Act::Yes);
            assert!(files.iter().all(|p| !p.exists()) && ui.clips.len() == n && ui.picked.is_empty() && first.exists());
            assert!(ui.dust.is_some() && ui.hold.is_some(), "no dust");
            settle();
            assert!(ui.dust.as_ref().unwrap().d.ends() && ui.hold.is_none(), "the dust does not end");
            // Undo: the files are there again, and the dust flies back.
            click(h, |a| *a == Act::Undo);
            assert!(files.iter().all(|p| p.exists()) && ui.dust.as_ref().unwrap().back, "undo");
            settle();
            assert!(ui.dust.is_none() && ui.clips.len() == n + files.len() && ui.undo.is_none());
            ui.delete(files.to_vec());
            assert!(files.iter().all(|p| !p.exists()));
            settle();
            let new = ui.clips[0].clone();
            let (old, copy) = (new.path.clone(), dir.join("limit.mp4"));
            std::fs::copy(&old, &copy).unwrap();
            ui.refresh();
            settle();
            let new = Clip { path: copy, ..new };
            // The storage limit: enough space is no question, too little space is one.
            ui.act(Act::Limit(250));
            assert!(ui.confirm.is_none() && Settings::load().limit_gb == 250);
            (ui.confirm, ui.limit_ask) = (Some(vec![new.path.clone()]), Some(20));
            settle();
            click(h, |a| *a == Act::No);
            assert!(new.path.exists() && ui.s.limit_gb == 250);
            (ui.confirm, ui.limit_ask) = (Some(vec![new.path.clone()]), Some(20));
            settle();
            click(h, |a| *a == Act::Yes);
            assert!(!new.path.exists() && Settings::load().limit_gb == 20 && ui.undo.is_some());
            settle();
            ui.act(Act::Limit(0));
            ui.undo = None;
            // A clip on a place without a recycle bin needs a second question, and a double click is no answer.
            if let Ok(d) = std::env::var("OPENCLIP_TEST_NO_BIN") {
                let far = PathBuf::from(d).join("far.mp4");
                std::fs::copy(&ui.clips[0].path, &far).unwrap();
                ui.act(Act::Delete(far.clone()));
                settle();
                ui.act(Act::Yes);
                assert!(far.exists() && ui.confirm == Some(vec![far.clone()]) && ui.focus == Some(Act::No));
                ui.act(Act::Yes);
                assert!(far.exists() && ui.confirm.is_some());
                settle();
                std::thread::sleep(std::time::Duration::from_millis(600));
                // A click beside the buttons takes the focus away.
                ui.focus = None;
                key(VK_RETURN.0 as u32);
                assert!(far.exists() && ui.confirm.is_none(), "Enter deleted it");
                ui.act(Act::Delete(far.clone()));
                ui.act(Act::Yes);
                std::thread::sleep(std::time::Duration::from_millis(650));
                settle();
                click(h, |a| *a == Act::Yes);
                assert!(!far.exists() && ui.confirm.is_none() && ui.undo.is_none());
                settle();
                // One clip goes to the recycle bin and one does not fit. "Undo" stays, after "Cancel" and after "Delete".
                let near = dir.join("near.mp4");
                std::fs::copy(&ui.clips[0].path, &near).unwrap();
                for yes in [false, true] {
                    std::fs::copy(&near, &far).unwrap();
                    (ui.confirm, ui.limit_ask, ui.forever) = (Some(vec![near.clone(), far.clone()]), None, None);
                    ui.act(Act::Yes);
                    assert!(!near.exists() && far.exists() && ui.confirm == Some(vec![far.clone()]));
                    std::thread::sleep(std::time::Duration::from_millis(650));
                    ui.act(if yes { Act::Yes } else { Act::No });
                    assert!(far.exists() != yes && ui.can_undo(), "{:?}", ui.note.as_ref().map(|n| &n.0));
                    println!("{}", ui.note.as_ref().unwrap().0);
                    ui.act(Act::Undo);
                    assert!(near.exists() && ui.undo.is_none());
                    settle();
                }
                std::fs::remove_file(&near).unwrap();
                ui.refresh();
                settle();
                println!("no recycle bin: ok");
            }
            // A drag inside the window does nothing.
            let q = place(|a| matches!(a, Act::Open(_)));
            mouse(h, WM_LBUTTONDOWN, q.x + 60.0, q.y + 60.0);
            let y = (q.y + 400.0).min(ui.h - 20.0);
            mouse(h, WM_MOUSEMOVE, q.x + 90.0, y);
            assert!(ui.down.is_some(), "the drag starts inside the window");
            mouse(h, WM_LBUTTONUP, q.x + 90.0, y);
            assert_eq!(ui.view.page, Page::Library);


            // A label for the game: filter and search.
            games::set(&first, "Counter-Strike 2").unwrap();
            ui.clips.iter_mut().for_each(|c| c.game = games::of(&c.path, &dir));
            assert_eq!(games::of(&first, &dir).as_deref(), Some("Counter-Strike 2"));
            click(h, |a| *a == Act::Go(Page::Library));
            settle();
            ui.query = "cs2".into();
            assert_eq!(ui.found().len(), 1);
            ui.query.clear();
            click(h, |a| *a == Act::SortMenu);
            click(h, |a| *a == Act::Game("counterstrike2".into()));
            assert_eq!((ui.found().len(), ui.game_name().as_deref()), (1, Some("Counter-Strike 2")));
            click(h, |a| *a == Act::ClearSearch);
            assert_eq!(ui.found().len(), n);
            settle();
            ui.favs.clear();
            click(h, |a| matches!(a, Act::Open(p) if *p == first)); // opens the viewer
            assert_eq!((ui.view.page, ui.view.clip.as_ref()), (Page::Viewer, Some(&first)));
            click(h, |a| matches!(a, Act::Fav(_)));
            assert!(std::fs::read_to_string(Settings::favorites_path()).unwrap().contains(&first.display().to_string()));

            // Viewer: waits for the user, then play, volume, next clip, full screen.
            let t = Instant::now();
            while ui.player.as_ref().unwrap().frame.is_none() && t.elapsed().as_secs() < 10 {
                pump(20);
            }
            pump(400);
            let p = ui.player.as_ref().unwrap();
            assert!(!p.playing() && p.pos() < 0.05, "an opened clip must wait: plays {}, at {}", p.playing(), p.pos());
            assert!(ui.player.as_ref().unwrap().frame.is_some());
            (*UI).paint();
            assert!(!ui.hits.iter().any(|x| matches!(x.1, Act::Menu(_) | Act::Edit(_))), "the bar has no menu and no edit button");
            click(h, |a| *a == Act::Play);
            let t = Instant::now();
            while ui.player.as_ref().unwrap().pos() < 0.3 && t.elapsed().as_secs() < 10 {
                pump(20);
            }
            println!("viewer reached 0.3 s after {} ms", t.elapsed().as_millis());
            assert!(ui.player.as_ref().unwrap().pos() >= 0.3, "viewer does not play");
            click(h, |a| *a == Act::Play);
            assert!(!ui.player.as_ref().unwrap().playing());
            click(h, |a| *a == Act::Mute);
            assert_eq!(Settings::load().volume, 0);
            click(h, |a| *a == Act::Mute);
            assert_eq!(Settings::load().volume, 80);
            let q = place(|a| *a == Act::Seek);
            let k = q.x + q.w * 0.5;
            mouse(h, WM_LBUTTONDOWN, k, q.y + 17.0);
            mouse(h, WM_LBUTTONUP, k, q.y + 17.0);
            pump(400);
            let (at, len) = (ui.player.as_ref().unwrap().pos(), ui.length());
            assert!((at - len * 0.5).abs() < 0.5, "seek to {at} of {len}");
            click(h, |a| *a == Act::Next);
            assert!(ui.view.page == Page::Viewer && ui.view.clip.as_ref() != Some(&first));
            click(h, |a| *a == Act::Prev);
            assert_eq!(ui.view.clip.as_ref(), Some(&first));
            SendMessageW(h, WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
            assert_eq!(ui.view.page, Page::Library);

            click(h, |a| *a == Act::FavOnly);
            assert_eq!(ui.found().len(), 1);
            settle();
            // The filter goes off: the other cards come in, they do not jump in.
            click(h, |a| *a == Act::FavOnly);
            ui.paint();
            assert!(ui.mo.busy && ui.list_time.elapsed().as_millis() < 200, "the cards have no motion");
            for v in 0..5 {
                click(h, |a| *a == Act::SortMenu);
                click(h, |a| *a == Act::Sort(v));
                pump(100);
                let l = ui.found();
                let ok = match v {
                    0 => l[0].time >= l[n - 1].time,
                    1 => l[0].time <= l[n - 1].time,
                    2 => l[0].len >= l[n - 1].len,
                    3 => l[0].bytes >= l[n - 1].bytes,
                    _ => l[0].name().to_lowercase() <= l[n - 1].name().to_lowercase(),
                };
                assert!(ok && Settings::load().sort == v, "sort {v}");
            }
            click(h, |a| *a == Act::SortMenu);
            click(h, |a| *a == Act::Sort(0));

            settle();
            // Editor: open from the menu, play, cut.
            let q = place(|a| matches!(a, Act::Open(p) if *p == first));
            mouse(h, WM_RBUTTONUP, q.x + 20.0, q.y + 20.0);
            click(h, |a| matches!(a, Act::Edit(_)));
            assert_eq!((ui.view.page, ui.view.clip.as_ref()), (Page::Editor, Some(&first)));
            // Another clip in the column, and back. This is no step in the history.
            let steps = ui.back.len();
            click(h, |a| matches!(a, Act::Edit(p) if *p != first));
            assert!(ui.view.page == Page::Editor && ui.view.clip.as_ref() != Some(&first) && ui.back.len() == steps);
            click(h, |a| matches!(a, Act::Edit(p) if *p == first));
            assert_eq!(ui.view.clip.as_ref(), Some(&first));
            // Fast changes from clip to clip: the picture is never black, and the last clip wins.
            let other = ui.clips.iter().find(|c| c.path != first).unwrap().path.clone();
            for i in 0..7 {
                let want = if i % 2 == 0 { other.clone() } else { first.clone() };
                click(h, |a| matches!(a, Act::Edit(p) if *p == want));
                let t = Instant::now();
                while t.elapsed().as_millis() < 120 {
                    pump(8);
                    ui.paint();
                    assert!(ui.player.as_ref().map_or(false, |p| p.frame.is_some()) || ui.last_pic.is_some(), "no picture");
                }
            }
            click(h, |a| matches!(a, Act::Edit(p) if *p == first));
            // The column goes away and comes back. The end mark stays at the end of the timeline all the time.
            settle();
            let far = || {
                let mut far = 0f32;
                let t = Instant::now();
                while t.elapsed().as_millis() < 500 {
                    pump(8);
                    let end = place(|a| *a == Act::TrimB);
                    far = far.max((end.x + 3.0 - (*UI).wave_box.right()).abs());
                }
                far
            };
            click(h, |a| *a == Act::Column);
            let off = far();
            settle();
            println!("end mark: at most {off:.2} from the end of the timeline");
            assert!(off < 0.5);
            ui.act(Act::Full);
            pump(300);
            assert!(ui.full.is_some() && !ui.playing(), "full screen starts the clip");
            ui.act(Act::Full);
            settle();
            assert!(!Settings::load().column && !ui.hits.iter().any(|x| matches!(x.1, Act::Edit(_))));
            click(h, |a| *a == Act::Column);
            assert!(far() < 0.5);
            settle();
            assert!(ui.hits.iter().any(|x| matches!(x.1, Act::Edit(_))));
            // From the viewer, the menu of the right mouse button and the tab "Editor" open the same clip in the editor.
            click(h, |a| *a == Act::Go(Page::Library));
            click(h, |a| matches!(a, Act::Open(p) if *p == first));
            mouse(h, WM_RBUTTONUP, 400.0, 300.0);
            assert!(matches!(&ui.menu, Some((_, _, Menu::Clip(p))) if *p == first));
            ui.menu = None;
            click(h, |a| *a == Act::Go(Page::Editor));
            assert_eq!((ui.view.page, ui.view.clip.as_ref()), (Page::Editor, Some(&first)));
            settle();
            // A busy computer needs longer.
            let t = Instant::now();
            while !(ui.player.as_ref().unwrap().frame.is_some() && ui.strip.iter().all(|s| s.1.is_some()) && ui.wave.len() == 240) && t.elapsed().as_secs() < 15 {
                pump(50);
                ui.paint();
            }
            let len = ui.length();
            assert!(ui.player.as_ref().unwrap().frame.is_some() && ui.strip.iter().all(|s| s.1.is_some()) && ui.wave.len() == 240 && len > 3.0, "player: {} of {} pictures, sound {}, length {len}", ui.strip.iter().filter(|s| s.1.is_some()).count(), ui.strip.len(), ui.wave.len());
            click(h, |a| *a == Act::Play);
            let t = Instant::now();
            while ui.player.as_ref().unwrap().pos() < 0.3 && t.elapsed().as_secs() < 15 {
                pump(20);
            }
            println!("playback reached 0.3 s after {} ms", t.elapsed().as_millis());
            assert!(ui.player.as_ref().unwrap().pos() >= 0.3, "no playback");
            click(h, |a| *a == Act::Play);
            let t = place(|a| *a == Act::Seek);
            for (a, k) in [(Act::TrimA, 0.4), (Act::TrimB, 0.7)] {
                let q = place(|x| *x == a);
                let y = q.y + q.h / 2.0;
                mouse(h, WM_LBUTTONDOWN, q.x + q.w / 2.0, y);
                mouse(h, WM_MOUSEMOVE, t.x + t.w * k, y);
                mouse(h, WM_LBUTTONUP, t.x + t.w * k, y);
            }
            assert!((ui.ends().0 - len * 0.4).abs() < 0.2 && (ui.ends().1 - len * 0.7).abs() < 0.2, "{:?}", ui.ends());
            println!("cut {:.2} to {:.2} of {len:.2} s", ui.ends().0, ui.ends().1);
            // The level line: pull it up. The clip gets louder.
            settle();
            let t = ui.wave_box;
            let i = (0..240).filter(|i| *i > 110 && *i < 150).max_by(|a, b| ui.wave[*a].total_cmp(&ui.wave[*b])).unwrap();
            let (x, y) = (t.x + t.w * i as f32 / 239.0, wave_place(t, 1.0, ui.wave[i]));
            println!("level {:.2} at {i}, line at {:.0} of {:.0}", ui.wave[i], y - t.y, t.h);
            mouse(h, WM_MOUSEMOVE, x, y);
            assert_eq!(ui.at(x, y).unwrap().1, Act::Gain);
            mouse(h, WM_LBUTTONDOWN, x, y);
            let up = (t.h - 12.0) * 0.25;
            mouse(h, WM_MOUSEMOVE, x, y - up);
            mouse(h, WM_LBUTTONUP, x, y - up);
            assert!((ui.gain - 1.5).abs() < 0.04, "gain {}", ui.gain);
            key(VK_UP.0 as u32);
            assert!((ui.gain - 1.55).abs() < 0.04, "gain {}", ui.gain);
            let wait = || {
                let t = Instant::now();
                while std::ptr::read_volatile(&(*UI).saving) && t.elapsed().as_secs() < 15 {
                    pump(10);
                }
                println!("saved after {} ms", t.elapsed().as_millis());
                pump(700);
                while (*UI).player.as_ref().map_or(true, |p| p.frame.is_none()) && t.elapsed().as_secs() < 25 {
                    pump(50);
                    (*UI).paint();
                }
                settle();
            };
            click(h, |a| *a == Act::SaveMenu);
            settle();
            assert!(ui.menu.is_some());
            key(0x4e); // N
            wait();
            assert_eq!(ui.clips.len(), n + 1);
            let new = ui.view.clip.clone().unwrap();
            assert!(new.display().to_string().ends_with("cut.mp4"), "{}", new.display());
            println!("new file: {:.2} s", ui.length());
            assert!((ui.length() - len * 0.3).abs() < 0.3 && ui.gain == 1.0 && !ui.is_changed());
            assert_eq!(games::of(&new, &dir).as_deref(), Some("Counter-Strike 2"), "the label goes with the cut");

            // Overwrite: the same name, shorter, and no new clip.
            let q = place(|x| *x == Act::TrimB);
            let t = place(|a| *a == Act::Seek);
            let y = q.y + q.h / 2.0;
            mouse(h, WM_LBUTTONDOWN, q.x + q.w / 2.0, y);
            mouse(h, WM_MOUSEMOVE, t.x + t.w * 0.5, y);
            mouse(h, WM_LBUTTONUP, t.x + t.w * 0.5, y);
            settle();
            click(h, |a| *a == Act::SaveMenu);
            settle();
            click(h, |a| *a == Act::SaveCut(true));
            wait();
            assert!(ui.snip.is_none());
            assert_eq!((ui.clips.len(), ui.view.clip.as_ref()), (n + 1, Some(&new)));
            assert!((ui.length() - len * 0.15).abs() < 0.3 && ui.player.as_ref().unwrap().frame.is_some(), "{:.2} s", ui.length());
            println!("overwritten: {:.2} s", ui.length());

            // Full screen and back: the same view, the same player at the same place, and nothing comes in again.
            let nr = (ui.turn, ui.open_nr);
            let was = (ui.w, ui.h);
            ui.full_screen();
            ui.paint();
            assert!(ui.w > was.0 && ui.full.is_some());
            settle();
            assert!(!ui.hits.iter().any(|x| matches!(x.1, Act::Menu(_) | Act::Edit(_))), "full screen has no menu and no edit button");
            ui.full_screen();
            ui.paint();
            assert_eq!((ui.w, ui.h), was);
            assert!((ui.turn, ui.open_nr) == nr && ui.mo.value((ui.mo.hash(("pick", new.as_os_str())), "enter")) == 1.0);
            settle();

            // Delete in the editor: ask first, then the next clip opens.
            let copy = dir.join("delete me.mp4");
            std::fs::copy(&first, &copy).unwrap();
            ui.refresh();
            ui.show(View { page: Page::Editor, clip: Some(copy.clone()) });
            settle();
            click(h, |a| matches!(a, Act::Delete(_)));
            assert!(copy.exists() && ui.confirm.is_some());
            settle();
            key(VK_RETURN.0 as u32);
            assert!(ui.dust.is_some(), "no dust in the editor");
            assert!(!copy.exists() && ui.view.page == Page::Editor && ui.view.clip.as_ref().map_or(false, |p| p.exists()));
            settle();
            click(h, |a| *a == Act::Undo);
            assert!(copy.exists() && ui.view == View { page: Page::Editor, clip: Some(copy.clone()) } && ui.dust.is_some(), "undo in the editor");
            settle();
            ui.delete(vec![copy.clone()]);
            assert!(!copy.exists() && ui.view.page == Page::Editor && ui.view.clip.as_ref().map_or(false, |p| p.exists()));
            ui.show(View { page: Page::Editor, clip: Some(new.clone()) });
            settle();

            // Rename the new file.
            click(h, |a| matches!(a, Act::Rename(_)));
            let e = ui.field.expect("field").0;
            let _ = SetWindowTextW(e, w!("my: cut"));
            ui.close_field(true);
            assert!(dir.join("my cut.mp4").exists() && !new.exists());
            let _ = DestroyWindow(h);
        }
    }
}
