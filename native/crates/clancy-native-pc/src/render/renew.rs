//! The card's queues are made anew when Windows has put the driver's scratch memory outside the card (`docs/PC_RENDER.md`, "Scratch memory").
//!
//! A program with more values than the card has registers keeps the rest in scratch memory, which the driver makes for each queue: 130 MiB and more. On a full
//! card Windows moves that out too, and nothing of ours can hold it there: the driver takes no priority for it. The few programs that use it are 40 times
//! slower then, a frame takes a quarter of a second, and it stays outside until gigabytes are free, which they never are on a small card. A new queue gets
//! new scratch memory, on the card if there is room for it at that moment.
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::strayed::WORTH_A_WORD;
use crate::d3d::err;

const WARM: &[u8] = include_bytes!("../../shaders/warm.dxil");

/// So many looks one after the other ([`super::strayed`]'s, every three seconds) before anything is done: much comes back by itself.
const LOOKS: u32 = 2;
/// Looks from one time to the next, while it does not help. After the last of them it is not done again until all was well.
const RESTS: [u32; 6] = [3, 5, 10, 20, 40, 100];
/// A frame is slow when it takes so many times as long as frames did before.
const SLOWER: f64 = 1.8;
/// One that takes less is never slow, and one that takes so long is, if nothing is known of those before (milliseconds).
const QUICK: f64 = 40.0;
const SLOW: f64 = 80.0;
/// Free VRAM required before creating new queues; dropping the old queue first and transiently evicting cold render targets
/// frees ~1 GiB during creation so cards with >= 192 MiB free can still land the replacement scratch pool in VRAM.
const SCRATCH_ROOM: u64 = 192 << 20;
/// Extra free VRAM over the headroom at the last failed attempt that warrants waking early for a recovery try.
const RECOVER_GAIN: u64 = 256 << 20;
/// Maximum number of extra headroom-triggered recovery tries before staying quiet until `outside` clears.
const MAX_RECOVER_TRIES: usize = 3;
/// Consecutive fluid looks (3 s each = 30 s) that reset retry exhaustion even when Windows keeps a non-zero floor outside VRAM.
const HEALTHY_RESET: u32 = 10;

/// What is to be done at the beginning of the next frame that is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Do {
    Nothing,
    Renew,
    /// The queues of before can go: the new ones have their memory by now.
    LetGo,
}

static NEXT: AtomicU8 = AtomicU8::new(0);
/// Frames shown since the last look, and the microseconds from the one before the first of them to the last.
static FRAMES: AtomicU64 = AtomicU64::new(0);
static TOOK: AtomicU64 = AtomicU64::new(0);

/// A frame is about to be shown: what is to be done before.
pub(super) fn next() -> Do {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let now = Instant::now();
    if let Some(before) = LAST.lock().unwrap_or_else(PoisonError::into_inner).replace(now) {
        FRAMES.fetch_add(1, Relaxed);
        TOOK.fetch_add((now - before).as_micros() as u64, Relaxed);
    }
    if NEXT.load(Relaxed) == 0 {
        return Do::Nothing;
    }
    match NEXT.swap(0, Relaxed) {
        1 => Do::Renew,
        2 => Do::LetGo,
        _ => Do::Nothing,
    }
}

/// `CLANCY_NATIVE_RENDER_RENEW=0`: never. `=<n>`: at every n-th look, whether there is a reason or not (for tests).
fn said() -> Option<u32> {
    static SAID: OnceLock<Option<u32>> = OnceLock::new();
    *SAID.get_or_init(|| std::env::var("CLANCY_NATIVE_RENDER_RENEW").ok()?.trim().parse().ok())
}

#[derive(Default)]
pub(super) struct Watch {
    /// Looks at which so much was outside, frames were slow and there was room, one after the other.
    ready: u32,
    /// What a frame takes when it is not slow.
    usual: Option<f64>,
    tries: usize,
    recover_tries: usize,
    rest: u32,
    /// Free VRAM headroom (`room - used`) observed at the last `Do::Renew` attempt.
    last_headroom: u64,
    /// Consecutive fluid (`!slow`, `takes > 0.0`) looks while `outside >= WORTH_A_WORD`.
    healthy: u32,
    /// Lowest `outside` observed during the current fluid period.
    min_outside: u64,
    /// Looks since a try, while the queues of before are still there.
    kept: bool,
    /// It was said that there is no room.
    full: bool,
    n: u32,
}

impl Watch {
    pub(super) fn look(&mut self, outside: u64, memory: [u64; 2]) {
        let frames = FRAMES.swap(0, Relaxed);
        // (None at all: something is loaded, or the game stands still.)
        let takes = if frames == 0 { 0.0 } else { TOOK.swap(0, Relaxed) as f64 / 1000.0 / frames as f64 };
        let what = match said() {
            Some(0) => Do::Nothing,
            Some(each) => {
                self.n += 1;
                if self.n.is_multiple_of(each) { Do::Renew } else { Do::LetGo }
            }
            None => self.then(outside, memory, takes),
        };
        match what {
            Do::Nothing => {}
            Do::Renew => {
                tracing::warn!(
                    "PC renderer: {} MiB lie outside the card and a frame takes {takes:.0} ms ({:.0} before): its queues are made anew, with scratch memory on the card",
                    outside >> 20,
                    self.usual.unwrap_or_default()
                );
                NEXT.store(1, Relaxed);
            }
            Do::LetGo => {
                // (Not over a renewal nobody has seen to yet: no frame was shown since.)
                let _ = NEXT.compare_exchange(0, 2, Relaxed, Relaxed);
            }
        }
    }

    fn then(&mut self, outside: u64, [used, room]: [u64; 2], takes: f64) -> Do {
        let before = std::mem::take(&mut self.kept);
        let idle = if before { Do::LetGo } else { Do::Nothing };
        self.rest = self.rest.saturating_sub(1);
        let slow = takes >= self.usual.map_or(SLOW, |u| (u * SLOWER).max(QUICK));
        if takes > 0.0 && (!slow || outside < WORTH_A_WORD) {
            self.usual = Some(self.usual.map_or(takes, |u| u * 0.8 + takes * 0.2));
        }
        if outside < WORTH_A_WORD {
            (self.ready, self.tries, self.recover_tries, self.rest, self.last_headroom, self.healthy, self.min_outside) = (0, 0, 0, 0, 0, 0, 0);
            return idle;
        }
        let headroom = room.saturating_sub(used);
        if !slow {
            self.ready = 0;
            if takes > 0.0 {
                self.min_outside = if self.healthy == 0 { outside } else { self.min_outside.min(outside) };
                self.healthy = self.healthy.saturating_add(1);
                if self.healthy >= HEALTHY_RESET {
                    (self.tries, self.recover_tries, self.rest, self.last_headroom) = (0, 0, 0, 0);
                    self.min_outside = outside;
                }
            }
            return idle;
        }
        if self.healthy > 0 {
            if outside >= self.min_outside.saturating_add(WORTH_A_WORD) {
                (self.tries, self.recover_tries, self.rest, self.last_headroom) = (0, 0, 0, 0);
                self.min_outside = outside;
            }
            self.healthy = 0;
        }
        // (While a process lacks room for a new queue's scratch memory (~130-380 MiB), new scratch lands outside at once. What lies outside counts as had.)
        if used.saturating_add(SCRATCH_ROOM) > room {
            if !std::mem::replace(&mut self.full, true) {
                tracing::info!(
                    "PC renderer: {} MiB lie outside the card and a frame takes {takes:.0} ms; new queues would find no room there ({} of {} MiB are had)",
                    outside >> 20,
                    used >> 20,
                    room >> 20
                );
            }
            self.ready = 0;
            return idle;
        }
        self.full = false;
        // If headroom jumped significantly after earlier retries failed, wake early (bounded) so newly freed VRAM can be used.
        let woke_on_gain = self.tries > 0 && headroom >= self.last_headroom.saturating_add(RECOVER_GAIN) && self.recover_tries < MAX_RECOVER_TRIES;
        if self.tries >= RESTS.len() && !woke_on_gain {
            self.ready = 0;
            return idle;
        }
        // (Just after something went there is no room yet, though the number says so: new scratch memory was put outside then.)
        self.ready += 1;
        if self.ready < LOOKS || (self.rest > 0 && !woke_on_gain) {
            return idle;
        }
        self.ready = 0;
        if woke_on_gain {
            self.recover_tries += 1;
            self.rest = RESTS[self.tries.min(RESTS.len() - 1)];
        } else {
            self.rest = RESTS[self.tries];
            self.tries += 1;
        }
        self.last_headroom = headroom;
        self.kept = true;
        Do::Renew
    }
}

/// Runs a tiny 1-group compute dispatch (`warm.dxil`, 2560 B/lane) on `queue` and waits for completion so the driver
/// allocates `queue`'s shared scratch pool in VRAM right now while cold render targets are evicted.
pub(super) fn warm_scratch(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Result<(), String> {
    let param = D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
        Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 } },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: 1,
        pParameters: &param,
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    // SAFETY: plain D3D12 objects created, executed, and synchronized before returning.
    unsafe {
        let mut blob = None;
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).map_err(err("a root signature for scratch warm-up"))?;
        let blob = blob.ok_or("no root signature for scratch warm-up")?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).map_err(err("a root signature for scratch warm-up"))?;
        let mut pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: ManuallyDrop::new(Some(root.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: WARM.as_ptr().cast(), BytecodeLength: WARM.len() },
            ..Default::default()
        };
        let pso = device.CreateComputePipelineState(&pso_desc);
        ManuallyDrop::drop(&mut pso_desc.pRootSignature);
        let pso: ID3D12PipelineState = pso.map_err(err("a pipeline for scratch warm-up"))?;
        let mut buf: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buf_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buf)
            .map_err(err("a buffer for scratch warm-up"))?;
        let buf = buf.ok_or("no buffer for scratch warm-up")?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(err("an allocator for scratch warm-up"))?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, Some(&pso)).map_err(err("a list for scratch warm-up"))?;
        list.SetComputeRootSignature(&root);
        list.SetComputeRootUnorderedAccessView(0, buf.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);
        list.Close().map_err(err("closing scratch warm-up list"))?;
        let cmd: ID3D12CommandList = list.cast().map_err(err("casting scratch warm-up list"))?;
        queue.ExecuteCommandLists(&[Some(cmd)]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err("a fence for scratch warm-up"))?;
        queue.Signal(&fence, 1).map_err(err("signalling scratch warm-up"))?;
        fence.SetEventOnCompletion(1, HANDLE::default()).map_err(err("waiting for scratch warm-up"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const ROOM: [u64; 2] = [6200 * MIB, 7030 * MIB];

    #[test]
    fn queues_are_made_anew_when_scratch_memory_is_outside_and_frames_are_slow() {
        let mut w = Watch::default();
        (0..9).for_each(|_| assert_eq!(w.then(0, ROOM, 25.0), Do::Nothing));
        assert_eq!(w.then(175 * MIB, ROOM, 250.0), Do::Nothing, "it may come back by itself");
        assert_eq!(w.then(175 * MIB, ROOM, 250.0), Do::Renew);
        // The old ones go at the next look, when the new ones have theirs.
        assert_eq!(w.then(0, ROOM, 26.0), Do::LetGo);
        assert_eq!(w.then(0, ROOM, 26.0), Do::Nothing);
        // It may happen again.
        w.then(175 * MIB, ROOM, 250.0);
        assert_eq!(w.then(175 * MIB, ROOM, 250.0), Do::Renew);
    }

    #[test]
    fn what_does_not_slow_the_card_or_has_no_room_is_left_alone() {
        let mut w = Watch::default();
        w.then(0, ROOM, 25.0);
        // Many PCs have 128 MiB outside from the start and lose nothing by it.
        (0..99).for_each(|_| assert_eq!(w.then(128 * MIB, ROOM, 27.0), Do::Nothing));
        // The new memory would be put outside like the old.
        (0..99).for_each(|_| assert_eq!(w.then(175 * MIB, [7040 * MIB, 7030 * MIB], 250.0), Do::Nothing));
        assert_eq!(w.then(175 * MIB, ROOM, 250.0), Do::Nothing, "it may just be going");
        assert_eq!(w.then(175 * MIB, ROOM, 250.0), Do::Renew, "there is room");
    }

    #[test]
    fn it_is_not_done_for_ever_when_it_does_not_help() {
        let mut w = Watch::default();
        w.then(0, ROOM, 25.0);
        let at: Vec<usize> = (0..400).filter(|_| w.then(300 * MIB, ROOM, 90.0) == Do::Renew).collect();
        assert_eq!(at, [1, 4, 9, 19, 39, 79]);
    }

    #[test]
    fn tight_headroom_below_scratch_size_does_not_burn_retries_and_later_room_wakes_recovery() {
        let mut w = Watch::default();
        w.then(0, ROOM, 25.0);
        // 150 MiB free (< 192 MiB SCRATCH_ROOM): must wait rather than burning retries into system RAM.
        let tight = [6880 * MIB, 7030 * MIB];
        for _ in 0..20 {
            assert_eq!(w.then(350 * MIB, tight, 80.0), Do::Nothing);
        }
        // Once >= 192 MiB is free, renew fires after LOOKS without having burned tries.
        let enough = [6838 * MIB, 7030 * MIB];
        assert_eq!(w.then(350 * MIB, enough, 80.0), Do::Nothing);
        assert_eq!(w.then(350 * MIB, enough, 80.0), Do::Renew);
        // Exhaust regular retries at `enough` headroom.
        for _ in 0..250 {
            let _ = w.then(350 * MIB, enough, 80.0);
        }
        assert_eq!(w.then(350 * MIB, enough, 80.0), Do::Nothing);
        // When >= 256 MiB more headroom frees up later, Watch wakes for a bounded recovery try.
        let roomy = [6000 * MIB, 7030 * MIB];
        assert_eq!(w.then(350 * MIB, roomy, 80.0), Do::Nothing);
        assert_eq!(w.then(350 * MIB, roomy, 80.0), Do::Renew);
        // Bounded: repeated ticks at the same `roomy` headroom do not renew forever.
        let extra = (0..100).filter(|_| w.then(350 * MIB, roomy, 80.0) == Do::Renew).count();
        assert_eq!(extra, 0);
    }

    #[test]
    fn warm_scratch_succeeds_on_new_queue() {
        let Some(gpu) = super::super::testgpu::Gpu::get() else { return };
        // SAFETY: plain queue creation on test device.
        let queue: ID3D12CommandQueue = unsafe {
            gpu.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
        }
        .expect("direct queue");
        warm_scratch(&gpu.device, &queue).expect("warm_scratch should succeed");
        let said = gpu.complaints();
        assert!(said.is_empty(), "{}", said.join(" | "));
    }

    #[test]
    fn pause_menu_high_fps_return_to_normal_gameplay_does_not_false_positive() {
        let mut w = Watch::default();
        // 3 min in a 120 FPS pause menu (8.3 ms) drags `usual` down to ~8.3 ms.
        for _ in 0..60 {
            assert_eq!(w.then(128 * MIB, ROOM, 8.3), Do::Nothing);
        }
        // Returning to normal 33 FPS gameplay (30 ms < 40 ms QUICK) must not trigger renew.
        for _ in 0..10 {
            assert_eq!(w.then(250 * MIB, ROOM, 30.0), Do::Nothing);
        }
        // A genuine scratch stall (95 ms) still renews after LOOKS.
        assert_eq!(w.then(250 * MIB, ROOM, 95.0), Do::Nothing);
        assert_eq!(w.then(250 * MIB, ROOM, 95.0), Do::Renew);
    }

    #[test]
    fn fluid_period_and_new_demotion_spike_reset_exhausted_retries_above_floor() {
        let mut w = Watch::default();
        w.then(0, ROOM, 25.0);
        // Exhaust regular retries at constant headroom.
        for _ in 0..250 {
            let _ = w.then(300 * MIB, ROOM, 95.0);
        }
        assert_eq!(w.then(300 * MIB, ROOM, 95.0), Do::Nothing);

        // 30 s (HEALTHY_RESET looks) of fluid frames while Windows keeps a 128 MiB floor (>= WORTH_A_WORD).
        // Zero-frame ticks (`takes == 0.0`) must not count toward HEALTHY_RESET.
        assert_eq!(w.then(128 * MIB, ROOM, 0.0), Do::Nothing);
        for _ in 0..HEALTHY_RESET {
            assert_eq!(w.then(128 * MIB, ROOM, 25.0), Do::Nothing);
        }
        // Even at the same headroom, renew is alive again on the next stall.
        assert_eq!(w.then(294 * MIB, ROOM, 102.0), Do::Nothing);
        assert_eq!(w.then(294 * MIB, ROOM, 102.0), Do::Renew);
        assert_eq!(w.then(128 * MIB, ROOM, 25.0), Do::LetGo);

        // Exhaust regular retries again.
        for _ in 0..250 {
            let _ = w.then(300 * MIB, ROOM, 95.0);
        }
        assert_eq!(w.then(300 * MIB, ROOM, 95.0), Do::Nothing);

        // A short fluid return (< HEALTHY_RESET) followed by a small bump (< WORTH_A_WORD) does not reset retries.
        for _ in 0..3 {
            assert_eq!(w.then(128 * MIB, ROOM, 25.0), Do::Nothing);
        }
        assert_eq!(w.then(160 * MIB, ROOM, 102.0), Do::Nothing);
        assert_eq!(w.then(160 * MIB, ROOM, 102.0), Do::Nothing);

        // A short fluid return at the 128 MiB floor followed by a fresh >= WORTH_A_WORD spike (128 -> 294 MiB) resets retries.
        for _ in 0..2 {
            assert_eq!(w.then(128 * MIB, ROOM, 25.0), Do::Nothing);
        }
        assert_eq!(w.then(294 * MIB, ROOM, 102.0), Do::Nothing);
        assert_eq!(w.then(294 * MIB, ROOM, 102.0), Do::Renew);
    }
}
