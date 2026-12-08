//! Skipping the title's Bink movies (`LARP_SKIP_BINK`). The title's own
//! Bink DLL stays loaded and opens every movie as before, but a movie that is
//! skipped is put on its last frame before its first one is shown and no
//! frame of it is decoded, so the title's own end-of-movie check ends it at
//! once. Off unless asked for: `1` skips the movies that do not loop (logos,
//! intros), `all` those that loop too (menu backgrounds, which then stay
//! dark). `LARP_SKIP_INTRO=1` skips only the intro, straight to the menu:
//! the title opens its movies from memory, so no name reaches the DLL, and
//! the intro is the first movie, skipped only when its size and length are
//! the intro's ([`INTRO`]); no later movie is skipped.
//!
//! Only the exports a player loop calls on an open movie are wrapped; they
//! all take the movie first and at most three integer or pointer arguments,
//! so a wrapper passes all four argument registers on unchanged. Opening,
//! frame buffers, sound and the decoding threads go straight to the DLL.
//! Each movie is looked at once, on the first of these calls for it, when
//! its looping flag is final (`BinkSetWillLoop` may change it after opening).
//!
//! A skipped looping movie never ends, so the title's player keeps calling
//! for its frames for as long as it is open. `BinkWait` paces those calls
//! at the movie's own frame rate, as it does for a movie that plays: it
//! answers "not yet" until the next frame is due. Answering "now" every
//! time left the title's Bink worker spinning through its frame loop, and
//! it holds a title lock while it does (#3322).
//!
//! Imports bound by the loader are wrapped ([`SkipMovies`]): those of the
//! executable and its DLLs at startup (beneath the FidelityFX interposer,
//! which only looks at its own DLL), and those of DLLs the title loads
//! later; a Bink export looked up with `GetProcAddress` is not.
//!
//! Written by C-GDev (fork PR 613, 75fe122c; the idea from XCL PR #1053,
//! code written anew for VIctory's loader), as carried in
//! CuteBooty/victory-8gb and lobomfz/VIctory-xmem (0a4aadf, 25b1a09);
//! the `VICTORY_` switches renamed `LARP_` for this tree.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_loader::{ImportResolver, Provenance, Resolution};
use larp_pe::ImportSymbol;

/// Which movies are skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Mode {
    Off,
    /// Movies that play once.
    NotLooping,
    All,
    /// Only the intro.
    Intro,
}

/// The intro's width, height and frame count; the title's other movies are
/// 1920x1080.
const INTRO: (u32, u32, u32) = (3840, 2160, 450);
/// Whether the first movie has been looked at ([`Mode::Intro`]).
static FIRST_SEEN: AtomicBool = AtomicBool::new(false);

/// `LARP_SKIP_BINK` (`0`, `1` or `all`), as [`larp_core::switch::word`]
/// reads it.
fn parse_mode(value: Option<&OsStr>) -> Mode {
    match larp_core::switch::word_in("LARP_SKIP_BINK", value, &["0", "1", "all"]) {
        Some("1") => Mode::NotLooping,
        Some("all") => Mode::All,
        _ => Mode::Off,
    }
}

/// The start of the player's movie structure (`HBINK` points at it).
#[repr(C)]
#[allow(dead_code)] // the layout; not every field is read
struct Movie {
    width: u32,
    height: u32,
    frames: u32,
    /// The frame shown now, from 1.
    frame_num: u32,
    last_frame_num: u32,
    frame_rate: u32,
    frame_rate_div: u32,
    read_error: u32,
    open_flags: u32,
}
const _: () = assert!(std::mem::offset_of!(Movie, open_flags) == 0x20);

/// `open_flags`: the movie starts over after its last frame.
const WILL_LOOP: u32 = 0x80;

/// The wrapped exports, in the order of [`WRAPPERS`].
const NAMES: [&str; 9] = [
    "BinkClose",
    "BinkWait",
    "BinkShouldSkip",
    "BinkDoFrame",
    "BinkDoFrameAsync",
    "BinkDoFrameAsyncMulti",
    "BinkDoFrameAsyncWait",
    "BinkNextFrame",
    "BinkGoto",
];
const CLOSE: usize = 0;

type Export = extern "system" fn(*mut Movie, usize, usize, usize) -> usize;

const WRAPPERS: [Export; 9] = [
    close,
    wait,
    should_skip,
    do_frame,
    do_frame_async,
    do_frame_async_multi,
    do_frame_async_wait,
    next_frame,
    goto,
];

/// The DLL's own address of each wrapped export (0 until bound).
static ORIGINALS: [AtomicUsize; 9] = [const { AtomicUsize::new(0) }; 9];
/// The [`Mode`] the wrappers were bound with.
static MODE: AtomicU8 = AtomicU8::new(Mode::Off as u8);
/// What was decided for an open movie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// It plays: the DLL is called.
    Played,
    /// Skipped, and it ends at once.
    Skipped,
    /// Skipped, and it loops: its frames are still asked for, paced at its
    /// frame rate; `due` is when the next one is.
    SkippedLooping { due: Option<Instant> },
}

/// Open movies seen so far, and what was decided for each.
static MOVIES: Mutex<Option<HashMap<usize, Seen>>> = Mutex::new(None);

/// The address an import of `dll!name` found at `address` is bound to:
/// a wrapper when movies are skipped and it is a wrapped Bink export.
pub fn wrap(dll: &str, name: &str, address: usize) -> usize {
    static FROM_ENV: OnceLock<Mode> = OnceLock::new();
    let mode = *FROM_ENV.get_or_init(|| {
        let mut mode = parse_mode(std::env::var_os("LARP_SKIP_BINK").as_deref());
        if mode == Mode::Off && std::env::var("LARP_SKIP_INTRO").is_ok_and(|v| v.trim() == "1") {
            mode = Mode::Intro;
        }
        if mode != Mode::Off {
            tracing::info!(?mode, "Bink movies are skipped");
        }
        mode
    });
    wrap_with(mode, dll, name, address)
}

fn wrap_with(mode: Mode, dll: &str, name: &str, address: usize) -> usize {
    let is_bink = dll
        .get(..4)
        .is_some_and(|start| start.eq_ignore_ascii_case("bink"));
    if mode == Mode::Off || !is_bink || address == 0 {
        return address;
    }
    let Some(i) = NAMES.iter().position(|&n| n == name) else {
        return address;
    };
    // One Bink DLL: the wrappers call the first one's exports.
    let first = ORIGINALS[i].compare_exchange(0, address, Ordering::AcqRel, Ordering::Acquire);
    if first.is_err_and(|bound| bound != address) {
        tracing::warn!(dll, name, "a second Bink DLL: its movies are not skipped");
        return address;
    }
    MODE.store(mode as u8, Ordering::Relaxed);
    WRAPPERS[i] as usize
}

/// Calls the DLL's own export `i`.
fn forward(i: usize, movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    let address = ORIGINALS[i].load(Ordering::Acquire);
    // SAFETY: only a wrapper calls this, and a wrapper is only bound once
    // its original is stored; every wrapped export has this shape (see the
    // module comment).
    let original: Export = unsafe { std::mem::transmute::<usize, Export>(address) };
    original(movie, a, b, c)
}

fn movies() -> std::sync::MutexGuard<'static, Option<HashMap<usize, Seen>>> {
    MOVIES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `movie` is skipped, deciding it the first time; a skipped movie
/// is (kept) on its last frame.
fn skipped(movie: *mut Movie) -> bool {
    let mut movies = movies();
    seen(&mut movies, movie).is_some_and(|seen| *seen != Seen::Played)
}

/// What is decided for `movie` (`None` for a null handle), deciding it the
/// first time.
fn seen(movies: &mut Option<HashMap<usize, Seen>>, movie: *mut Movie) -> Option<&mut Seen> {
    if movie.is_null() {
        return None;
    }
    let movies = movies.get_or_insert_with(HashMap::new);
    let seen = movies.entry(movie as usize).or_insert_with(|| {
        // SAFETY: the title passes the handle the DLL opened; it points at
        // the movie structure, which starts with `Movie`.
        let m = unsafe { &*movie };
        let looping = m.open_flags & WILL_LOOP != 0;
        let mode = MODE.load(Ordering::Relaxed);
        let wanted = if mode == Mode::Intro as u8 {
            let first = !FIRST_SEEN.swap(true, Ordering::Relaxed);
            first && (m.width, m.height, m.frames) == INTRO
        } else {
            !looping || mode == Mode::All as u8
        };
        let skip = m.frames > 0 && wanted;
        tracing::info!(
            width = m.width,
            height = m.height,
            frames = m.frames,
            looping,
            skip,
            "Bink movie"
        );
        match (skip, looping) {
            (false, _) => Seen::Played,
            (true, false) => Seen::Skipped,
            (true, true) => Seen::SkippedLooping { due: None },
        }
    });
    if *seen != Seen::Played {
        // SAFETY: as above; the title reads these fields, the DLL does not
        // run for this movie any more (except to close it).
        unsafe {
            let frames = (*movie).frames;
            (*movie).frame_num = frames;
            (*movie).last_frame_num = frames;
        }
    }
    Some(seen)
}

/// The time between two frames of a movie of `rate / div` frames a second;
/// 30 a second when the movie gives none, and at most a second.
fn frame_time(rate: u32, div: u32) -> Duration {
    if rate == 0 || div == 0 {
        return Duration::from_secs(1) / 30;
    }
    Duration::from_secs_f64(f64::from(div) / f64::from(rate)).min(Duration::from_secs(1))
}

/// `BinkWait`'s answer for a skipped looping movie at `now`: 0 ("show the
/// next frame") once a frame is due, then 1 ("not yet") until the next one.
fn paced(due: &mut Option<Instant>, now: Instant, frame: Duration) -> usize {
    match *due {
        Some(at) if now < at => 1,
        _ => {
            *due = Some(now + frame);
            0
        }
    }
}

/// `BinkWait`: a movie that plays asks the DLL; a skipped one that ends
/// never waits; a skipped looping one is paced ([`paced`]).
extern "system" fn wait(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    let answer = {
        let mut movies = movies();
        match seen(&mut movies, movie) {
            None | Some(Seen::Played) => None,
            Some(Seen::Skipped) => Some(0),
            Some(Seen::SkippedLooping { due }) => {
                // SAFETY: as in `seen`.
                let frame = unsafe { frame_time((*movie).frame_rate, (*movie).frame_rate_div) };
                Some(paced(due, Instant::now(), frame))
            }
        }
    };
    answer.unwrap_or_else(|| forward(1, movie, a, b, c))
}

extern "system" fn close(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
    if let Some(movies) = movies().as_mut() {
        movies.remove(&(movie as usize));
    }
    forward(CLOSE, movie, a, b, c)
}

/// Generates the wrapper of export `$i` (in [`NAMES`]): it answers
/// `$skipped` for a skipped movie and calls the DLL for any other.
macro_rules! wrapper {
    ($name:ident, $i:literal, $skipped:expr) => {
        extern "system" fn $name(movie: *mut Movie, a: usize, b: usize, c: usize) -> usize {
            if skipped(movie) {
                return $skipped;
            }
            forward($i, movie, a, b, c)
        }
    };
}

// Nothing to skip; decoding done at once (a started asynchronous decode is
// reported started and finished); no advancing or seeking off the last
// frame. (`BinkWait` is [`wait`] above.)
wrapper!(should_skip, 2, 0);
wrapper!(do_frame, 3, 0);
wrapper!(do_frame_async, 4, 1);
wrapper!(do_frame_async_multi, 5, 1);
wrapper!(do_frame_async_wait, 6, 1);
wrapper!(next_frame, 7, 0);
wrapper!(goto, 8, 0);

/// Resolves through `inner`, binding the title's Bink exports to the
/// wrappers above when `LARP_SKIP_BINK` asks for it.
pub struct SkipMovies<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for SkipMovies<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        match (self.inner.resolve(dll, symbol), symbol) {
            (
                Resolution::Found {
                    address,
                    provenance: Provenance::Title,
                },
                ImportSymbol::Name { name, .. },
            ) => Resolution::Found {
                address: wrap(dll, name, address),
                provenance: Provenance::Title,
            },
            (found, _) => found,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_values() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(mode(""), Mode::Off);
        assert_eq!(mode("0"), Mode::Off);
        assert_eq!(mode("1"), Mode::NotLooping);
        assert_eq!(mode("all"), Mode::All);
        assert_eq!(mode(" ALL "), Mode::All);
        assert_eq!(mode("yes"), Mode::Off);
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static CLOSED: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn dll_wait(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CALLS.fetch_add(1, Ordering::Relaxed);
        7
    }
    extern "system" fn dll_next(movie: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the test's own movie.
        unsafe { (*movie).frame_num += 1 };
        0
    }
    extern "system" fn dll_close(_: *mut Movie, _: usize, _: usize, _: usize) -> usize {
        CLOSED.fetch_add(1, Ordering::Relaxed);
        0
    }

    fn movie(frames: u32, open_flags: u32) -> Box<Movie> {
        Box::new(Movie {
            width: 1920,
            height: 1080,
            frames,
            frame_num: 1,
            last_frame_num: 0,
            frame_rate: 30,
            frame_rate_div: 1,
            read_error: 0,
            open_flags,
        })
    }

    #[test]
    fn a_skipped_looping_movie_is_paced_at_its_frame_rate() {
        let frame = frame_time(30, 1);
        assert!((frame.as_secs_f64() - 1.0 / 30.0).abs() < 1e-9);
        assert_eq!(frame_time(30000, 1001), Duration::from_secs_f64(1001.0 / 30000.0));
        assert_eq!(frame_time(0, 1), Duration::from_secs(1) / 30);
        assert_eq!(frame_time(30, 0), Duration::from_secs(1) / 30);
        assert_eq!(frame_time(1, 10), Duration::from_secs(1));

        let start = Instant::now();
        let mut due = None;
        assert_eq!(paced(&mut due, start, frame), 0, "the first frame is due at once");
        assert_eq!(paced(&mut due, start, frame), 1);
        assert_eq!(paced(&mut due, start + frame / 2, frame), 1);
        assert_eq!(paced(&mut due, start + frame, frame), 0);
        assert_eq!(paced(&mut due, start + frame, frame), 1);
        // A late call shows one frame, then waits a whole frame again; it
        // does not catch up with a burst.
        assert_eq!(paced(&mut due, start + frame * 10, frame), 0);
        assert_eq!(paced(&mut due, start + frame * 10, frame), 1);
        assert_eq!(paced(&mut due, start + frame * 11, frame), 0);
    }

    // The wrappers' state is global, so all of it in one test.
    #[test]
    fn skips_movies_and_passes_the_rest_through() {
        let bind = |mode, dll: &str, name: &str, f: Export| -> Export {
            let address = wrap_with(mode, dll, name, f as usize);
            // SAFETY: either `f` or a wrapper of the same type.
            unsafe { std::mem::transmute::<usize, Export>(address) }
        };
        let dll = "Bink2Scarlett.dll";
        // Off, other DLLs and exports that are not wrapped stay as they are.
        assert_eq!(wrap_with(Mode::Off, dll, "BinkWait", 0x1000), 0x1000);
        assert_eq!(wrap_with(Mode::All, "game.dll", "BinkWait", 0x1000), 0x1000);
        assert_eq!(wrap_with(Mode::All, dll, "BinkGetRects", 0x1000), 0x1000);

        let wait = bind(Mode::NotLooping, dll, "BinkWait", dll_wait);
        let next = bind(Mode::NotLooping, dll, "BinkNextFrame", dll_next);
        let close = bind(Mode::NotLooping, dll, "BinkClose", dll_close);
        let do_async = bind(Mode::NotLooping, dll, "BinkDoFrameAsyncMulti", dll_wait);
        assert_ne!(wait as usize, dll_wait as *const () as usize);
        // A second Bink DLL keeps its own exports.
        assert_eq!(
            wrap_with(Mode::NotLooping, "bink2other.dll", "BinkWait", 0x2000),
            0x2000
        );

        // A movie that plays once is on its last frame at its first wait,
        // and stays there; the DLL is not called until it is closed.
        let mut intro = movie(300, 0);
        let intro_ptr: *mut Movie = &mut *intro;
        assert_eq!(wait(intro_ptr, 0, 0, 0), 0);
        assert_eq!((intro.frame_num, intro.last_frame_num), (300, 300));
        assert_eq!(do_async(intro_ptr, 0, 0, 0), 1);
        assert_eq!(next(intro_ptr, 0, 0, 0), 0);
        assert_eq!(intro.frame_num, 300);
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);

        // A looping one plays.
        let mut menu = movie(120, WILL_LOOP);
        let menu_ptr: *mut Movie = &mut *menu;
        assert_eq!(wait(menu_ptr, 0, 0, 0), 7);
        next(menu_ptr, 0, 0, 0);
        assert_eq!(menu.frame_num, 2);
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);

        close(intro_ptr, 0, 0, 0);
        close(menu_ptr, 0, 0, 0);
        assert_eq!(CLOSED.load(Ordering::Relaxed), 2);
        assert!(movies().as_ref().unwrap().is_empty());

        // With `all`, looping movies are skipped too (decided per movie,
        // when it is first seen); its first frame is due at once, the next
        // one only a frame later, so the title's player does not spin.
        bind(Mode::All, dll, "BinkWait", dll_wait);
        let mut menu = movie(120, WILL_LOOP);
        menu.frame_rate = 1;
        let menu_ptr: *mut Movie = &mut *menu;
        assert_eq!(wait(menu_ptr, 0, 0, 0), 0);
        assert_eq!(menu.frame_num, 120);
        assert_eq!(wait(menu_ptr, 0, 0, 0), 1);
        assert_eq!(wait(menu_ptr, 0, 0, 0), 1);
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
        close(menu_ptr, 0, 0, 0);
        // One that ends still never waits.
        let mut logo = movie(60, 0);
        let logo_ptr: *mut Movie = &mut *logo;
        assert_eq!(wait(logo_ptr, 0, 0, 0), 0);
        assert_eq!(wait(logo_ptr, 0, 0, 0), 0);
        close(logo_ptr, 0, 0, 0);
        // A null handle (a failed open) goes to the DLL.
        assert_eq!(wait(std::ptr::null_mut(), 0, 0, 0), 7);

        // The intro only: the first movie, when it is the 4K one of 450
        // frames; not another movie, nor a later one like the intro.
        bind(Mode::Intro, dll, "BinkWait", dll_wait);
        let intro = || {
            let mut m = movie(450, 0);
            (m.width, m.height) = (3840, 2160);
            m
        };
        let mut first = intro();
        let first_ptr: *mut Movie = &mut *first;
        let mut again = intro();
        let again_ptr: *mut Movie = &mut *again;
        let mut logo = movie(450, 0);
        let logo_ptr: *mut Movie = &mut *logo;
        assert_eq!(wait(first_ptr, 0, 0, 0), 0);
        assert_eq!(first.frame_num, 450);
        assert_eq!(wait(again_ptr, 0, 0, 0), 7);
        assert_eq!(wait(logo_ptr, 0, 0, 0), 7);
        for m in [first_ptr, again_ptr, logo_ptr] {
            close(m, 0, 0, 0);
        }
        // A first movie that is not the intro: nothing is skipped.
        FIRST_SEEN.store(false, Ordering::Relaxed);
        let mut logo = movie(450, 0);
        let logo_ptr: *mut Movie = &mut *logo;
        let mut late = intro();
        let late_ptr: *mut Movie = &mut *late;
        assert_eq!(wait(logo_ptr, 0, 0, 0), 7);
        assert_eq!(wait(late_ptr, 0, 0, 0), 7);
        close(logo_ptr, 0, 0, 0);
        close(late_ptr, 0, 0, 0);
    }
}
