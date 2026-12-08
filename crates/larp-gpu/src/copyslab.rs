//! Host copies of buffer objects placed in shared heaps (`LARP_COPY_SLAB=1`).
//!
//! A host copy of a buffer object (`crate::shadow`'s uploaded copies) was one
//! committed buffer each: the driver took 330 to 1300 µs to make it, in the
//! thread that preparing a submission's pass over the view heap
//! (`crate::draw`) runs on, so 2,575 of them at a heap's first pass took a
//! second, and a hundred in a frame of play made it 30 to 190 ms (the hitches
//! of the run's frame times). Here the copies are placed in 64 MiB heaps of
//! buffers, in first-fit ranges: placing takes microseconds. A range goes
//! back when the host destroys its buffer (a minimal COM object in the
//! buffer's private data, as `crate::hostmem` counts bytes), so the memory
//! is never reused while the card or the layer may still use the buffer.
//!
//! A placed buffer is not zeroed as a committed one is: only for copies whose
//! every byte up to their length goes up from title memory before it is read
//! (`Shadow::uploaded_copy`'s); where no upload memory can be made for that
//! first upload, `lookup` makes a committed (zeroed) copy instead.
//! Memory of heaps is counted into the copies' pool whole, as the card takes
//! it.
//!
//! Copies of memory the GPU owns (`Shadow::owned_copy`) are placed too (with
//! `LARP_SHADOW_PLACED=1`), but in a different kind of heap: see
//! [`owned`].

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a heap made for more copies.
const SLAB: u64 = 64 << 20;
/// Ranges are on this (a buffer's placement alignment).
const ALIGN: u64 = 64 << 10;

/// `LARP_COPY_SLAB=1`: uploaded host copies are placed in shared heaps.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_COPY_SLAB").is_ok_and(|v| !matches!(v.trim(), "" | "0" | "off")))
}

/// `LARP_SHADOW_PLACED=1` (off by default): the host copies of memory the GPU owns
/// (`Shadow::owned_copy`) are placed too, in heaps that are only ever given
/// new (zeroed) memory: see [`owned`].
pub(crate) fn owned_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_SHADOW_PLACED").is_ok_and(|v| !matches!(v.trim(), "" | "0" | "off")))
}

/// Heaps of owned copies: each with the first byte nothing was placed on
/// (memory of a heap that is new is zeroed, as a committed buffer's is, and
/// that is all a copy of memory the GPU owns may be given: it is read where
/// nothing wrote it). A range of a destroyed buffer is not given again: its
/// bytes are what the buffer left. A heap with no buffer left is let go
/// whole (its memory is the card's again), and the next buffers make a new
/// one: nothing but a fresh heap is zeroed.
struct Fresh {
    heap: ID3D12Heap,
    bytes: u64,
    next: u64,
    live: u32,
}

#[derive(Default)]
struct FreshHeaps {
    /// By number, which a [`Range`] names; `None` for one let go.
    slots: Vec<Option<Fresh>>,
    /// The heap new buffers go in.
    cur: Option<usize>,
}

static FRESH: Mutex<FreshHeaps> = Mutex::new(FreshHeaps { slots: Vec::new(), cur: None });

/// The largest owned copy placed here; larger ones stay committed.
const OWNED_MOST: u64 = 16 << 20;

struct Slab {
    heap: ID3D12Heap,
    /// Free ranges: offset to length, apart and not touching.
    free: BTreeMap<u64, u64>,
}

static SLABS: Mutex<Vec<Slab>> = Mutex::new(Vec::new());

/// Counts: buffers placed, ranges given back, heaps made, placements refused.
pub(crate) static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A range of heap `slab` of `size` bytes, taken first-fit.
fn take(slabs: &mut [Slab], size: u64) -> Option<(usize, u64)> {
    for (n, slab) in slabs.iter_mut().enumerate() {
        let found = slab.free.iter().find(|&(_, &len)| len >= size).map(|(&at, &len)| (at, len));
        if let Some((at, len)) = found {
            slab.free.remove(&at);
            if len > size {
                slab.free.insert(at + size, len - size);
            }
            return Some((n, at));
        }
    }
    None
}

/// A range given back, held until what may still name it is done: the submission that follows
/// its release has finished (a list being recorded, or held in a queue, or a table not yet sent
/// may still hold its address) and four frames have begun.
struct Held {
    slab: usize,
    at: u64,
    size: u64,
    submission: u64,
    frame: u64,
}

static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());
/// How many ranges `HELD` holds, so that a look with none held takes no lock.
static HELD_COUNT: AtomicU64 = AtomicU64::new(0);
/// Frames a range waits besides the submission.
const HELD_FRAMES: u64 = 4;

fn hold(slab: usize, at: u64, size: u64) {
    let held = Held {
        slab,
        at,
        size,
        submission: crate::host::started() + 1,
        frame: crate::frame::current() + HELD_FRAMES,
    };
    let mut list = HELD.lock().unwrap_or_else(|e| e.into_inner());
    list.push(held);
    // Kept with the list, under its lock: `give_held` reads it to skip the lock.
    HELD_COUNT.store(list.len() as u64, Ordering::Relaxed);
}

/// Gives back the held ranges that may go.
fn give_held() {
    if HELD_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let (finished, frame) = (crate::host::finished(), crate::frame::current());
    let ready: Vec<Held> = {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let (ready, keep) = std::mem::take(&mut *held)
            .into_iter()
            .partition(|h| finished >= h.submission && frame >= h.frame);
        *held = keep;
        HELD_COUNT.store(held.len() as u64, Ordering::Relaxed);
        ready
    };
    for held in ready {
        give(held.slab, held.at, held.size);
    }
}

fn give(slab: usize, at: u64, size: u64) {
    let mut slabs = SLABS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slab) = slabs.get_mut(slab) else { return };
    let (mut at, mut size) = (at, size);
    if let Some((&before, &len)) = slab.free.range(..at).next_back()
        && before + len == at
    {
        slab.free.remove(&before);
        (at, size) = (before, len + size);
    }
    if let Some(&len) = slab.free.get(&(at + size)) {
        slab.free.remove(&(at + size));
        size += len;
    }
    slab.free.insert(at, size);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// A buffer of `size` bytes (a multiple of 64 KiB) placed in a shared heap,
/// as `Host::uav_buffer` describes it; `None` where it cannot be made (the
/// caller makes a committed one).
pub(crate) fn buffer(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    let size = size.max(1).next_multiple_of(ALIGN);
    give_held();
    let (slab, at, heap) = loop {
        let mut slabs = SLABS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((slab, at)) = take(&mut slabs, size) {
            break (slab, at, slabs[slab].heap.clone());
        }
        // A heap more, made with the lock held (a few of them in a run).
        let bytes = size.max(SLAB);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if unsafe { device.CreateHeap(&desc, &mut heap) }.is_err() {
            COUNT[3].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let heap = heap?;
        crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
        slabs.push(Slab { heap, free: BTreeMap::from([(0, bytes)]) });
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain placement in a live heap, on a range no live buffer holds.
    let made = unsafe { device.CreatePlacedResource(&heap, at, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
    let Some(buffer) = made.ok().and(buffer) else {
        give(slab, at, size);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    // The range goes back when the host destroys the buffer.
    let range = Box::into_raw(Box::new(Range { methods: &METHODS, refs: AtomicU32::new(1), slab, at, size, owned: false }));
    // SAFETY: a COM object of ours, its first field its method table.
    let unknown = unsafe { IUnknown::from_raw(range.cast()) };
    // SAFETY: a plain call on a live object; the host takes a reference of its
    // own and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // `unknown` goes here and gives the range back with the buffer
        // still alive: the buffer is let go, not used.
        drop(buffer);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// A placed buffer's range: private data of the buffer, a minimal COM object
/// (its first field the table of `IUnknown`'s three methods) whose last
/// release gives the range back.
#[repr(C)]
struct Range {
    methods: &'static Methods,
    refs: AtomicU32,
    slab: usize,
    at: u64,
    size: u64,
    /// Of a heap of owned copies (`FRESH`): the range is not given back; the
    /// heap goes when its last buffer does.
    owned: bool,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Range::query, add_ref: Range::add_ref, release: Range::release };

/// The key of a [`Range`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x6d1c_a05e_7b94_4f20_8e3a_b2c9_41f7_d6a8);

impl Range {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Range`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Range::add_ref(this);
                *out = this;
                windows::Win32::Foundation::S_OK
            } else {
                *out = std::ptr::null_mut();
                windows::Win32::Foundation::E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Range`.
        unsafe { &*this.cast::<Range>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Range`.
        let left = unsafe { &*this.cast::<Range>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let range = unsafe { Box::from_raw(this.cast::<Range>()) };
            if range.owned {
                let gone = {
                    let mut fresh = FRESH.lock().unwrap_or_else(|e| e.into_inner());
                    let n = range.slab;
                    let empty = fresh.slots.get_mut(n).and_then(Option::as_mut).is_some_and(|f| {
                        f.live = f.live.saturating_sub(1);
                        f.live == 0
                    });
                    if empty {
                        if fresh.cur == Some(n) {
                            fresh.cur = None;
                        }
                        fresh.slots[n].take()
                    } else {
                        None
                    }
                };
                // The heap goes here, with no lock held.
                drop(gone);
            } else {
                hold(range.slab, range.at, range.size);
            }
        }
        left
    }
}

/// A buffer of `size` bytes (a multiple of 64 KiB) of memory the GPU owns,
/// placed in a heap of new memory (zeroed) as `Host::owned_title_buffer`
/// makes a committed one; `None` where it cannot be (the caller makes a
/// committed one).
///
/// A range is never given again: only a fresh heap is zeroed. A heap is let
/// go when its last buffer is destroyed, so memory is not reclaimed piece by
/// piece.
pub(crate) fn owned(device: &ID3D12Device10, size: u64) -> Option<ID3D12Resource> {
    let size = size.max(1).next_multiple_of(ALIGN);
    if size > OWNED_MOST {
        return None;
    }
    let (slab, at, heap) = loop {
        let mut fresh = FRESH.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = fresh.cur
            && let Some(f) = fresh.slots[n].as_mut()
            && f.bytes - f.next >= size
        {
            let at = f.next;
            f.next += size;
            f.live += 1;
            break (n, at, f.heap.clone());
        }
        let bytes = SLAB;
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation; a new heap is zeroed (no CREATE_NOT_ZEROED).
        if unsafe { device.CreateHeap(&desc, &mut heap) }.is_err() {
            return None;
        }
        let heap = heap?;
        crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
        let fresh_heap = Some(Fresh { heap, bytes, next: 0, live: 0 });
        let n = match fresh.slots.iter().position(Option::is_none) {
            Some(n) => {
                fresh.slots[n] = fresh_heap;
                n
            }
            None => {
                fresh.slots.push(fresh_heap);
                fresh.slots.len() - 1
            }
        };
        fresh.cur = Some(n);
    };
    let desc = D3D12_RESOURCE_DESC1 {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain placement in a live heap, on a range nothing was placed on.
    let made = unsafe { device.CreatePlacedResource2(&heap, at, &desc, D3D12_BARRIER_LAYOUT_UNDEFINED, None, None, &mut buffer) };
    let Some(buffer) = made.ok().and(buffer) else {
        // The range is not used: the heap counts one buffer less, and is let go (as `Range` lets one
        // go) if that leaves it with none.
        let gone = {
            let mut fresh = FRESH.lock().unwrap_or_else(|e| e.into_inner());
            let empty = fresh.slots.get_mut(slab).and_then(Option::as_mut).is_some_and(|f| {
                f.live = f.live.saturating_sub(1);
                f.live == 0
            });
            if empty {
                if fresh.cur == Some(slab) {
                    fresh.cur = None;
                }
                fresh.slots[slab].take()
            } else {
                None
            }
        };
        drop(gone);
        return None;
    };
    let range = Box::into_raw(Box::new(Range { methods: &METHODS, refs: AtomicU32::new(1), slab, at, size, owned: true }));
    // SAFETY: a COM object of ours, its first field its method table.
    let unknown = unsafe { IUnknown::from_raw(range.cast()) };
    // SAFETY: a plain call on a live object; the host releases its reference
    // when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        drop(buffer);
        return None;
    }
    Some(buffer)
}
