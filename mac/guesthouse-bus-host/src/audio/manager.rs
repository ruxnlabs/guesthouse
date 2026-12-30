// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! On-demand audio manager thread (`gh-audio-mgr`).

#[cfg(target_os = "macos")]
use super::coreaudio::{CoreAudioOutput, DefaultOutputListener};
use super::mic::MicIngest;
use super::render::{
    AudioShm, CaptureRingState, PacingClock, PlaybackRenderState, clamp_audio_period, clamp_audio_rate,
    init_audio_ring, playback_ring_unread_bytes, produce_capture_frames, render_playback_frames,
    write_audio_header,
};
use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair};
use guesthouse_bus_proto::{
    GH_AUDIO_CAPTURE_REGION_SIZE, GH_AUDIO_CAPTURE_RING_CAP, GH_AUDIO_CAPTURE_RING_OFF, GH_AUDIO_NUM_QUEUES,
    GH_AUDIO_PLAYBACK_REGION_SIZE, GH_AUDIO_PLAYBACK_RING_CAP, GH_AUDIO_PLAYBACK_RING_OFF,
    GH_AUDIO_QUEUE_CAPTURE, GH_AUDIO_QUEUE_PLAYBACK, GH_BUS_MSIX_AUDIO_CAPTURE, GH_BUS_MSIX_AUDIO_PLAYBACK,
    GH_BUS_RING_F_GUEST_TO_HOST, GH_BUS_RING_F_HOST_TO_GUEST,
};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) const SILENCE_TIMEOUT_NS: u64 = 500_000_000; // 500 ms
#[cfg(target_os = "macos")]
const COREAUDIO_IDLE_POLL: Duration = Duration::from_millis(100);
#[cfg(target_os = "macos")]
const COREAUDIO_RETRY_INITIAL_NS: u64 = 200_000_000; // 200 ms
#[cfg(target_os = "macos")]
const COREAUDIO_RETRY_MAX_DELAY_NS: u64 = 2_000_000_000; // 2 s
#[cfg(target_os = "macos")]
const COREAUDIO_RETRY_MAX_ATTEMPTS: u32 = 8;
const SW_PACE_MIN_MS: u64 = 2;
const SW_PACE_MAX_MS: u64 = 8;
const SW_MAX_FRAMES_PER_TICK: usize = 2048;
const CTRL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) const TAG_STOP: usize = 1;
pub(super) const TAG_CTRL: usize = 2;
pub(super) const TAG_DB_PLAYBACK: usize = 3;
pub(super) const TAG_DB_CAPTURE: usize = 4;
pub(super) const TAG_PB_IRQ: usize = 5;
pub(super) const TAG_MIC_LISTENER: usize = 6;
pub(super) const TAG_MIC_CLIENT: usize = 7;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BackendPreference {
    #[cfg(target_os = "macos")]
    #[default]
    CoreAudioWithFallback,
    #[cfg(any(test, target_os = "linux"))]
    #[cfg_attr(target_os = "linux", default)]
    SoftwareSinkOnly,
}

pub(super) struct ControlSync {
    state: Mutex<ControlSyncState>,
    cv: Condvar,
}

struct ControlSyncState {
    req_seq: u64,
    ack_seq: u64,
    exited: bool,
}

impl ControlSync {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(ControlSyncState { req_seq: 0, ack_seq: 0, exited: false }),
            cv: Condvar::new(),
        }
    }

    pub(super) fn bump_request(&self) -> u64 {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.req_seq = g.req_seq.wrapping_add(1);
        g.req_seq
    }

    fn current_request(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).req_seq
    }

    fn ack(&self, seq: u64) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if seq > g.ack_seq {
            g.ack_seq = seq;
        }
        self.cv.notify_all();
    }

    fn mark_exited(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.exited = true;
        g.ack_seq = g.req_seq;
        self.cv.notify_all();
    }

    pub(super) fn wait_for(&self, target_seq: u64) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining = CTRL_WAIT_TIMEOUT;
        while !g.exited && g.ack_seq < target_seq && !remaining.is_zero() {
            let start = Instant::now();
            let (next, res) = self.cv.wait_timeout(g, remaining).unwrap_or_else(|e| e.into_inner());
            g = next;
            if res.timed_out() {
                break;
            }
            remaining = remaining.saturating_sub(start.elapsed());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlaybackRunMode {
    Stopped,
    #[cfg(target_os = "macos")]
    CoreAudio,
    SoftwareSink,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CoreAudioRecovery {
    attempts: u32,
    next_retry_ns: Option<u64>,
}

#[cfg(target_os = "macos")]
impl CoreAudioRecovery {
    fn clear(&mut self) {
        self.attempts = 0;
        self.next_retry_ns = None;
    }

    fn schedule_after_failure(&mut self, now_ns: u64) {
        if self.attempts >= COREAUDIO_RETRY_MAX_ATTEMPTS {
            self.next_retry_ns = None;
            return;
        }
        let delay = COREAUDIO_RETRY_INITIAL_NS
            .saturating_mul(1u64 << self.attempts.min(10))
            .min(COREAUDIO_RETRY_MAX_DELAY_NS);
        self.attempts += 1;
        self.next_retry_ns = Some(now_ns.saturating_add(delay));
    }

    fn is_due(&self, now_ns: u64) -> bool {
        self.next_retry_ns.is_some_and(|deadline| now_ns >= deadline)
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputSwitchAction {
    None,
    InvalidateStoppedUnit,
    RecreateCoreAudio,
}

#[cfg(target_os = "macos")]
fn plan_output_switch_action(
    backend_pref: BackendPreference,
    playback_mode: PlaybackRunMode,
    device_changed: bool,
    retry_due: bool,
) -> OutputSwitchAction {
    match backend_pref {
        BackendPreference::CoreAudioWithFallback => match playback_mode {
            PlaybackRunMode::Stopped => {
                if device_changed {
                    OutputSwitchAction::InvalidateStoppedUnit
                } else {
                    OutputSwitchAction::None
                }
            }
            PlaybackRunMode::CoreAudio => {
                if device_changed {
                    OutputSwitchAction::RecreateCoreAudio
                } else {
                    OutputSwitchAction::None
                }
            }
            PlaybackRunMode::SoftwareSink => {
                if device_changed || retry_due {
                    OutputSwitchAction::RecreateCoreAudio
                } else {
                    OutputSwitchAction::None
                }
            }
        },
        #[cfg(test)]
        BackendPreference::SoftwareSinkOnly => OutputSwitchAction::None,
    }
}

pub(super) struct ManagerRuntime {
    pub(super) shm: AudioShm,
    pub(super) callbacks: Arc<HostCallbacks>,
    pub(super) render_state: Arc<PlaybackRenderState>,
    pub(super) enable_capture: bool,
    pub(super) backend_pref: BackendPreference,
    pub(super) silence_timeout_ns: u64,
    #[cfg(target_os = "macos")]
    coreaudio: Option<CoreAudioOutput>,
    #[cfg(target_os = "macos")]
    output_listener: Option<DefaultOutputListener>,
    #[cfg(target_os = "macos")]
    coreaudio_recovery: CoreAudioRecovery,
    playback_mode: PlaybackRunMode,
    sw_pb_pace: PacingClock,
    sw_scratch: Vec<f32>,
    capture_running: bool,
    cap_pace: PacingClock,
    cap_state: CaptureRingState,
    pb_epoch: u32,
    cap_epoch: u32,
}

impl ManagerRuntime {
    pub(super) fn new(
        shm: AudioShm,
        callbacks: Arc<HostCallbacks>,
        render_state: Arc<PlaybackRenderState>,
        enable_capture: bool,
        backend_pref: BackendPreference,
        silence_timeout_ns: u64,
        now_ns: u64,
    ) -> Self {
        #[cfg(target_os = "macos")]
        let output_listener = match backend_pref {
            BackendPreference::CoreAudioWithFallback => match DefaultOutputListener::register() {
                Ok(listener) => Some(listener),
                Err(status) => {
                    static LOGGED_LISTENER_ERR: AtomicBool = AtomicBool::new(false);
                    if !LOGGED_LISTENER_ERR.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "guesthouse-audio: default output listener registration failed (OSStatus {status})"
                        );
                    }
                    None
                }
            },
            #[cfg(test)]
            BackendPreference::SoftwareSinkOnly => None,
        };
        Self {
            shm,
            callbacks,
            render_state,
            enable_capture,
            backend_pref,
            silence_timeout_ns,
            #[cfg(target_os = "macos")]
            coreaudio: None,
            #[cfg(target_os = "macos")]
            output_listener,
            #[cfg(target_os = "macos")]
            coreaudio_recovery: CoreAudioRecovery::default(),
            playback_mode: PlaybackRunMode::Stopped,
            sw_pb_pace: PacingClock::new(now_ns),
            sw_scratch: Vec::new(),
            capture_running: false,
            cap_pace: PacingClock::new(now_ns),
            cap_state: CaptureRingState::default(),
            pb_epoch: 1,
            cap_epoch: 1,
        }
    }

    fn start_playback(&mut self) {
        if self.playback_mode != PlaybackRunMode::Stopped {
            return;
        }
        let now_ns = self.render_state.now_ns();
        self.render_state.last_audio_ns.store(now_ns, Ordering::Release);

        let backend = self.backend_pref;
        self.playback_mode = match backend {
            #[cfg(target_os = "macos")]
            BackendPreference::CoreAudioWithFallback => {
                self.coreaudio_recovery.clear();
                if self.try_start_coreaudio() {
                    PlaybackRunMode::CoreAudio
                } else {
                    self.coreaudio_recovery.schedule_after_failure(now_ns);
                    self.sw_pb_pace.reset(now_ns);
                    PlaybackRunMode::SoftwareSink
                }
            }
            #[cfg(any(test, target_os = "linux"))]
            BackendPreference::SoftwareSinkOnly => {
                self.sw_pb_pace.reset(now_ns);
                PlaybackRunMode::SoftwareSink
            }
        };

        let hdr = self.shm.audio_header();
        let pb_ring = self.shm.ring_hdr_at(GH_AUDIO_PLAYBACK_RING_OFF as usize);
        pb_ring.cons_sleeping.store(0, Ordering::Release);
        hdr.host_playback_running.store(1, Ordering::Release);
    }

    #[cfg(target_os = "macos")]
    fn ensure_output_listener(&mut self) {
        if self.output_listener.is_none()
            && self.backend_pref == BackendPreference::CoreAudioWithFallback
            && let Ok(listener) = DefaultOutputListener::register()
        {
            self.output_listener = Some(listener);
        }
    }

    #[cfg(target_os = "macos")]
    fn create_and_start_coreaudio(&mut self) -> bool {
        let state_ptr = Arc::as_ptr(&self.render_state);
        // SAFETY: `self.render_state` is owned by `ManagerRuntime` and dropped strictly
        // after `self.coreaudio` is dropped in `shutdown()`.
        let Ok(mut au) = (unsafe {
            CoreAudioOutput::new(self.render_state.sample_rate, self.render_state.channels, state_ptr)
        }) else {
            return false;
        };

        if au.start().is_ok() {
            self.coreaudio = Some(au);
            self.ensure_output_listener();
            true
        } else {
            drop(au);
            false
        }
    }

    #[cfg(target_os = "macos")]
    fn try_start_coreaudio(&mut self) -> bool {
        self.ensure_output_listener();
        if self.output_listener.as_ref().is_some_and(DefaultOutputListener::take_changed) {
            self.coreaudio = None;
        }
        if let Some(ref mut au) = self.coreaudio {
            if au.start().is_ok() {
                return true;
            }
            // Device may have changed; recreate once before falling back.
            self.coreaudio = None;
        }
        self.create_and_start_coreaudio()
    }

    #[cfg(target_os = "macos")]
    fn recreate_coreaudio(&mut self) -> bool {
        // Stop and dispose the existing AudioUnit before binding to the new default device.
        self.coreaudio = None;
        self.create_and_start_coreaudio()
    }

    #[cfg(target_os = "macos")]
    fn handle_default_output_change(&mut self, now_ns: u64) {
        let device_changed = self.output_listener.as_ref().is_some_and(DefaultOutputListener::take_changed);
        self.apply_output_device_change(device_changed, now_ns, Self::recreate_coreaudio);
    }

    #[cfg(target_os = "macos")]
    fn apply_output_device_change(
        &mut self,
        device_changed: bool,
        now_ns: u64,
        recreate: impl FnOnce(&mut Self) -> bool,
    ) {
        let retry_due = self.coreaudio_recovery.is_due(now_ns);
        match plan_output_switch_action(self.backend_pref, self.playback_mode, device_changed, retry_due) {
            OutputSwitchAction::None => {}
            OutputSwitchAction::InvalidateStoppedUnit => {
                self.coreaudio = None;
                self.coreaudio_recovery.clear();
            }
            OutputSwitchAction::RecreateCoreAudio => {
                if device_changed {
                    self.coreaudio_recovery.clear();
                }
                if recreate(self) {
                    self.coreaudio_recovery.clear();
                    self.playback_mode = PlaybackRunMode::CoreAudio;
                } else {
                    self.coreaudio = None;
                    self.coreaudio_recovery.schedule_after_failure(now_ns);
                    if self.playback_mode != PlaybackRunMode::SoftwareSink {
                        self.sw_pb_pace.reset(now_ns);
                    }
                    self.playback_mode = PlaybackRunMode::SoftwareSink;
                }
            }
        }
    }

    fn stop_playback(&mut self) {
        if self.playback_mode == PlaybackRunMode::Stopped {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(ref mut au) = self.coreaudio {
                au.stop();
            }
            self.coreaudio_recovery.clear();
        }
        self.playback_mode = PlaybackRunMode::Stopped;

        let hdr = self.shm.audio_header();
        let pb_ring = self.shm.ring_hdr_at(GH_AUDIO_PLAYBACK_RING_OFF as usize);
        pb_ring.cons_sleeping.store(1, Ordering::Release);
        hdr.host_playback_running.store(0, Ordering::Release);
    }

    fn start_capture(&mut self) {
        if !self.enable_capture || self.capture_running {
            return;
        }
        let now_ns = self.render_state.now_ns();
        self.cap_pace.reset(now_ns);
        self.cap_state.frames_since_irq = 0;
        self.capture_running = true;
        self.shm.audio_header().host_capture_running.store(1, Ordering::Release);
    }

    fn stop_capture(&mut self) {
        if !self.capture_running {
            return;
        }
        self.capture_running = false;
        self.shm.audio_header().host_capture_running.store(0, Ordering::Release);
    }

    pub(super) fn handle_playback_doorbell(&mut self) {
        if self.render_state.vm_paused.load(Ordering::Acquire) {
            return;
        }
        let hdr = self.shm.audio_header();
        let active = hdr.playback_active.load(Ordering::Acquire) != 0;
        let unread = playback_ring_unread_bytes(&self.render_state);
        if active || unread > 0 {
            let now_ns = self.render_state.now_ns();
            self.render_state.last_audio_ns.store(now_ns, Ordering::Release);
            if self.playback_mode == PlaybackRunMode::Stopped {
                self.start_playback();
            }
        }
    }

    pub(super) fn handle_capture_doorbell(&mut self) {
        if !self.enable_capture || self.render_state.vm_paused.load(Ordering::Acquire) {
            return;
        }
        let active = self.shm.audio_header().capture_active.load(Ordering::Acquire) != 0;
        if active {
            self.start_capture();
        } else {
            self.stop_capture();
        }
    }

    pub(super) fn handle_ctrl(&mut self) {
        if self.render_state.reset_requested.swap(false, Ordering::AcqRel) {
            self.stop_playback();
            self.stop_capture();
            let _ = self.render_state.take_playback_irq_pending();

            self.render_state.pb_tail.store(0, Ordering::Release);
            self.pb_epoch = self.pb_epoch.wrapping_add(1).max(1);
            let pb_ring = self.shm.ring_hdr_at(GH_AUDIO_PLAYBACK_RING_OFF as usize);
            init_audio_ring(
                pb_ring,
                GH_AUDIO_QUEUE_PLAYBACK,
                GH_AUDIO_PLAYBACK_RING_CAP,
                GH_AUDIO_PLAYBACK_REGION_SIZE,
                GH_BUS_RING_F_GUEST_TO_HOST,
                GH_BUS_MSIX_AUDIO_PLAYBACK,
            );
            pb_ring.epoch.store(self.pb_epoch, Ordering::Release);

            self.cap_state.head = 0;
            self.cap_state.frames_since_irq = 0;
            self.cap_epoch = self.cap_epoch.wrapping_add(1).max(1);
            let cap_ring = self.shm.ring_hdr_at(GH_AUDIO_CAPTURE_RING_OFF as usize);
            init_audio_ring(
                cap_ring,
                GH_AUDIO_QUEUE_CAPTURE,
                GH_AUDIO_CAPTURE_RING_CAP,
                GH_AUDIO_CAPTURE_REGION_SIZE,
                GH_BUS_RING_F_HOST_TO_GUEST,
                GH_BUS_MSIX_AUDIO_CAPTURE,
            );
            cap_ring.epoch.store(self.cap_epoch, Ordering::Release);

            write_audio_header(
                self.shm.audio_header(),
                self.render_state.sample_rate,
                self.render_state.channels as u16,
                self.enable_capture,
                self.render_state.mixer_volume.load(Ordering::Acquire),
                self.render_state.mixer_muted.load(Ordering::Acquire),
                self.render_state.pb_frames_consumed.load(Ordering::Acquire),
                self.render_state.pb_underruns.load(Ordering::Acquire),
                self.cap_state.frames_produced,
                self.cap_state.overruns,
            );

            self.render_state.frames_since_irq.store(0, Ordering::Relaxed);
        }

        if self.render_state.vm_paused.load(Ordering::Acquire) {
            self.stop_playback();
            self.stop_capture();
            return;
        }

        // VM resumed: restart playback/capture if still active or buffered.
        let (pb_active, cap_active) = {
            let hdr = self.shm.audio_header();
            (
                hdr.playback_active.load(Ordering::Acquire) != 0,
                hdr.capture_active.load(Ordering::Acquire) != 0,
            )
        };
        let unread = playback_ring_unread_bytes(&self.render_state);
        if (pb_active || unread > 0) && self.playback_mode == PlaybackRunMode::Stopped {
            self.start_playback();
        }
        if self.enable_capture && cap_active && !self.capture_running {
            self.start_capture();
        }
    }

    pub(super) fn tick_active(&mut self, mic: Option<&mut MicIngest>) {
        if self.render_state.vm_paused.load(Ordering::Acquire) {
            self.stop_playback();
            self.stop_capture();
            return;
        }

        let now_ns = self.render_state.now_ns();

        #[cfg(target_os = "macos")]
        self.handle_default_output_change(now_ns);

        // Advance software playback pacing sink when active.
        if self.playback_mode == PlaybackRunMode::SoftwareSink {
            let mut frames_due = self
                .sw_pb_pace
                .take_frames(now_ns, self.render_state.sample_rate)
                .min(SW_MAX_FRAMES_PER_TICK * 4);
            let ch = self.render_state.channels.max(1) as usize;
            while frames_due > 0 {
                let chunk = frames_due.min(SW_MAX_FRAMES_PER_TICK);
                let sample_len = chunk * ch;
                if self.sw_scratch.len() < sample_len {
                    self.sw_scratch.resize(sample_len, 0.0);
                }
                let _ = render_playback_frames(&self.render_state, &mut self.sw_scratch[..sample_len]);
                frames_due -= chunk;
            }
        }

        // Advance capture pacing when enabled & active (real mic PCM only when host viewer
        // holds `mic.sock` open; otherwise exact +0 silence).
        if self.capture_running {
            let hdr = self.shm.audio_header();
            if hdr.capture_active.load(Ordering::Acquire) == 0 {
                self.stop_capture();
            } else {
                let cap_rate = hdr.capture_rate.load(Ordering::Acquire);
                let rate = clamp_audio_rate(cap_rate, self.render_state.sample_rate);
                let frames_due = self.cap_pace.take_frames(now_ns, rate).min(SW_MAX_FRAMES_PER_TICK * 4);
                produce_capture_frames(
                    &self.shm,
                    &self.callbacks,
                    frames_due,
                    &mut self.cap_state,
                    self.render_state.channels,
                    self.enable_capture,
                    mic,
                );
            }
        }

        // Enforce 500 ms silence/emptiness auto-stop for playback.
        if self.playback_mode != PlaybackRunMode::Stopped {
            let check_ns = self.render_state.now_ns();
            let last_ns = self.render_state.last_audio_ns.load(Ordering::Acquire);
            let idle_ns = check_ns.saturating_sub(last_ns);
            let active = self.shm.audio_header().playback_active.load(Ordering::Acquire) != 0;
            let unread = playback_ring_unread_bytes(&self.render_state);

            if idle_ns >= self.silence_timeout_ns && (unread == 0 || !active) {
                self.stop_playback();
                // Dekker barrier: ensure any bytes pushed concurrently by the guest
                // immediately before observing `host_playback_running == 0` are not missed.
                fence(Ordering::SeqCst);
                let new_unread = playback_ring_unread_bytes(&self.render_state);
                let new_active = self.shm.audio_header().playback_active.load(Ordering::Acquire) != 0;
                if new_unread > unread || (new_active && !active) {
                    self.start_playback();
                }
            }
        }
    }

    pub(super) fn next_timeout(&self) -> Option<Duration> {
        if self.playback_mode == PlaybackRunMode::SoftwareSink || self.capture_running {
            let hdr = self.shm.audio_header();
            let pb_period = clamp_audio_period(hdr.playback_period_frames.load(Ordering::Acquire));
            let cap_period = clamp_audio_period(hdr.capture_period_frames.load(Ordering::Acquire));
            let (period_frames, rate) =
                match (self.playback_mode == PlaybackRunMode::SoftwareSink, self.capture_running) {
                    (true, true) => (pb_period.min(cap_period), self.render_state.sample_rate.max(1)),
                    (true, false) => (pb_period, self.render_state.sample_rate.max(1)),
                    (false, true) => (
                        cap_period,
                        clamp_audio_rate(
                            hdr.capture_rate.load(Ordering::Acquire),
                            self.render_state.sample_rate,
                        ),
                    ),
                    (false, false) => unreachable!(),
                };
            let period_ms =
                (u64::from(period_frames) * 1000 / u64::from(rate)).clamp(SW_PACE_MIN_MS, SW_PACE_MAX_MS);
            return Some(Duration::from_millis(period_ms));
        }
        #[cfg(target_os = "macos")]
        if self.playback_mode == PlaybackRunMode::CoreAudio {
            return Some(COREAUDIO_IDLE_POLL);
        }
        // An idle manager needs no timer.
        None
    }

    pub(super) fn shutdown(&mut self) {
        self.stop_playback();
        self.stop_capture();
        #[cfg(target_os = "macos")]
        {
            self.output_listener = None;
            self.coreaudio = None;
        }
    }
}

impl Drop for ManagerRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(super) fn handle_mic_listener_event(kq: &Poller, mic: &mut MicIngest) {
    if let Some(client_fd) = mic.on_listener_readable(kq) {
        if kq.add_read(client_fd, TAG_MIC_CLIENT).is_err() {
            mic.disconnect_client();
        } else {
            let _ = mic.on_client_readable();
        }
    }
}

pub(super) fn handle_mic_client_event(ev_ident: libc::uintptr_t, mic: &mut MicIngest) {
    if mic.client_fd().is_some_and(|fd| fd as libc::uintptr_t == ev_ident) {
        let _ = mic.on_client_readable();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn audio_manager_loop(
    kq: Poller,
    doorbells: Arc<[Doorbell; GH_AUDIO_NUM_QUEUES as usize]>,
    stop_pipe: Arc<PipePair>,
    ctrl_pipe: Arc<PipePair>,
    ctrl_sync: Arc<ControlSync>,
    mut mic_ingest: Option<MicIngest>,
    mut rt: ManagerRuntime,
) {
    let mut events = [crate::os_poll::Event::default(); 16];

    loop {
        let timeout = rt.next_timeout();
        let timeout = mic_ingest.as_mut().map_or(timeout, |m| m.sync_timeout(&kq, timeout));
        let Ok(n) = kq.wait(&mut events, timeout) else {
            break;
        };

        let mut should_stop = false;
        let mut saw_ctrl = false;
        let mut saw_pb_db = false;
        let mut saw_cap_db = false;
        let mut saw_pb_irq = false;

        for ev in &events[..n] {
            match ev.tag {
                TAG_STOP => {
                    stop_pipe.drain();
                    should_stop = true;
                    break;
                }
                TAG_CTRL => {
                    ctrl_pipe.drain();
                    saw_ctrl = true;
                }
                TAG_DB_PLAYBACK => {
                    doorbells[GH_AUDIO_QUEUE_PLAYBACK as usize].drain();
                    saw_pb_db = true;
                }
                TAG_DB_CAPTURE => {
                    doorbells[GH_AUDIO_QUEUE_CAPTURE as usize].drain();
                    saw_cap_db = true;
                }
                TAG_PB_IRQ => {
                    rt.render_state.pb_irq_pipe.drain();
                    saw_pb_irq = true;
                }
                TAG_MIC_LISTENER => {
                    if let Some(ref mut mic) = mic_ingest {
                        handle_mic_listener_event(&kq, mic);
                    }
                }
                TAG_MIC_CLIENT => {
                    if let Some(ref mut mic) = mic_ingest {
                        handle_mic_client_event(ev.ident, mic);
                    }
                }
                _ => {}
            }
        }

        if should_stop {
            break;
        }

        if saw_pb_irq && rt.render_state.take_playback_irq_pending() {
            rt.callbacks.raise_msix(u32::from(GH_BUS_MSIX_AUDIO_PLAYBACK));
        }
        if saw_ctrl {
            let seq = ctrl_sync.current_request();
            rt.handle_ctrl();
            ctrl_sync.ack(seq);
        }
        if saw_pb_db {
            rt.handle_playback_doorbell();
        }
        if saw_cap_db {
            rt.handle_capture_doorbell();
        }

        rt.tick_active(mic_ingest.as_mut());
    }

    rt.shutdown();
    ctrl_sync.mark_exited();
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::audio::render::MonotonicClock;
    use crate::shm::ShmRegion;
    use guesthouse_bus_proto::GH_BUS_BAR4_AUDIO_SIZE;
    use std::path::Path;

    fn test_runtime(backend_pref: BackendPreference) -> ManagerRuntime {
        let shm = Arc::new(
            ShmRegion::create_anonymous_unlinked(
                Path::new("/tmp"),
                "gh-audio-mgr-switch",
                GH_BUS_BAR4_AUDIO_SIZE as usize,
            )
            .expect("create anonymous audio shm"),
        );
        let audio_shm = AudioShm::Region(shm);
        let callbacks = Arc::new(HostCallbacks::default());
        let pb_irq_pipe = Arc::new(PipePair::new().expect("create pb_irq_pipe"));
        let clock = MonotonicClock::new();
        let now_ns = clock.now_ns();
        let render_state = Arc::new(PlaybackRenderState::new(
            audio_shm.clone(),
            Arc::clone(&callbacks),
            pb_irq_pipe,
            clock,
            48_000,
            2,
            255,
            true,
        ));
        ManagerRuntime::new(
            audio_shm,
            callbacks,
            render_state,
            false,
            backend_pref,
            SILENCE_TIMEOUT_NS,
            now_ns,
        )
    }

    #[test]
    fn default_output_device_change_restart_and_fallback_transitions() {
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::CoreAudioWithFallback,
                PlaybackRunMode::CoreAudio,
                false,
                false,
            ),
            OutputSwitchAction::None
        );
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::CoreAudioWithFallback,
                PlaybackRunMode::Stopped,
                true,
                false,
            ),
            OutputSwitchAction::InvalidateStoppedUnit
        );
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::CoreAudioWithFallback,
                PlaybackRunMode::CoreAudio,
                true,
                false,
            ),
            OutputSwitchAction::RecreateCoreAudio
        );
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::CoreAudioWithFallback,
                PlaybackRunMode::SoftwareSink,
                true,
                false,
            ),
            OutputSwitchAction::RecreateCoreAudio
        );
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::CoreAudioWithFallback,
                PlaybackRunMode::SoftwareSink,
                false,
                true,
            ),
            OutputSwitchAction::RecreateCoreAudio
        );
        assert_eq!(
            plan_output_switch_action(
                BackendPreference::SoftwareSinkOnly,
                PlaybackRunMode::SoftwareSink,
                true,
                true,
            ),
            OutputSwitchAction::None
        );

        let mut rt = test_runtime(BackendPreference::CoreAudioWithFallback);
        let t0 = rt.render_state.now_ns();

        // Stopped + device change: stays Stopped and does not invoke recreate.
        let mut calls = 0usize;
        rt.apply_output_device_change(true, t0, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 0);
        assert_eq!(rt.playback_mode, PlaybackRunMode::Stopped);

        // Running in CoreAudio + no change: no-op.
        rt.playback_mode = PlaybackRunMode::CoreAudio;
        rt.apply_output_device_change(false, t0, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 0);
        assert_eq!(rt.playback_mode, PlaybackRunMode::CoreAudio);

        // Running in CoreAudio + device change + recreate succeeds: restarts immediately in CoreAudio.
        rt.apply_output_device_change(true, t0, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 1);
        assert_eq!(rt.playback_mode, PlaybackRunMode::CoreAudio);

        // Running in CoreAudio + device change + recreate fails: falls back cleanly to SoftwareSink.
        rt.apply_output_device_change(true, t0 + 1_000_000, |_| {
            calls += 1;
            false
        });
        assert_eq!(calls, 2);
        assert_eq!(rt.playback_mode, PlaybackRunMode::SoftwareSink);

        // Running in SoftwareSink fallback + later device change + recreate succeeds: returns to CoreAudio.
        rt.apply_output_device_change(true, t0 + 2_000_000, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 3);
        assert_eq!(rt.playback_mode, PlaybackRunMode::CoreAudio);

        // SoftwareSinkOnly never attempts CoreAudio recreation on device change.
        let mut sw_rt = test_runtime(BackendPreference::SoftwareSinkOnly);
        sw_rt.playback_mode = PlaybackRunMode::SoftwareSink;
        let mut sw_calls = 0usize;
        sw_rt.apply_output_device_change(true, t0, |_| {
            sw_calls += 1;
            true
        });
        assert_eq!(sw_calls, 0);
        assert_eq!(sw_rt.playback_mode, PlaybackRunMode::SoftwareSink);
    }

    #[test]
    fn software_sink_recovery_backoff_recovers_and_is_bounded() {
        let mut rt = test_runtime(BackendPreference::CoreAudioWithFallback);
        let t0 = 1_000_000_000u64;
        rt.playback_mode = PlaybackRunMode::CoreAudio;

        // Device switch while BT/USB output is settling: initial recreate fails, schedules 200 ms retry.
        let mut calls = 0usize;
        rt.apply_output_device_change(true, t0, |_| {
            calls += 1;
            false
        });
        assert_eq!(calls, 1);
        assert_eq!(rt.playback_mode, PlaybackRunMode::SoftwareSink);

        // Before 200 ms: no retry yet.
        rt.apply_output_device_change(false, t0 + COREAUDIO_RETRY_INITIAL_NS - 1, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 1);

        // At 200 ms: retry #1 still fails -> next retry delayed by 400 ms.
        let t1 = t0 + COREAUDIO_RETRY_INITIAL_NS;
        rt.apply_output_device_change(false, t1, |_| {
            calls += 1;
            false
        });
        assert_eq!(calls, 2);
        assert_eq!(rt.playback_mode, PlaybackRunMode::SoftwareSink);

        // Before t1 + 400 ms: no retry yet.
        rt.apply_output_device_change(false, t1 + COREAUDIO_RETRY_INITIAL_NS * 2 - 1, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 2);

        // At t1 + 400 ms: device has settled, recreate succeeds -> returns to CoreAudio.
        let t2 = t1 + COREAUDIO_RETRY_INITIAL_NS * 2;
        rt.apply_output_device_change(false, t2, |_| {
            calls += 1;
            true
        });
        assert_eq!(calls, 3);
        assert_eq!(rt.playback_mode, PlaybackRunMode::CoreAudio);
        assert_eq!(rt.coreaudio_recovery, CoreAudioRecovery::default());

        // Exhaust all bounded retries on a permanently unavailable output device.
        let mut now = t2 + 10_000_000;
        let mut fail_calls = 0u32;
        rt.apply_output_device_change(true, now, |_| {
            fail_calls += 1;
            false
        });
        assert_eq!(fail_calls, 1);
        for _ in 0..(COREAUDIO_RETRY_MAX_ATTEMPTS + 4) {
            now += COREAUDIO_RETRY_MAX_DELAY_NS;
            rt.apply_output_device_change(false, now, |_| {
                fail_calls += 1;
                false
            });
        }
        // 1 initial attempt + COREAUDIO_RETRY_MAX_ATTEMPTS retries, then stops probing.
        assert_eq!(fail_calls, 1 + COREAUDIO_RETRY_MAX_ATTEMPTS);
        assert_eq!(rt.playback_mode, PlaybackRunMode::SoftwareSink);

        // A subsequent device-change event resets the retry budget and recovers immediately.
        rt.apply_output_device_change(true, now + 1_000_000, |_| {
            fail_calls += 1;
            true
        });
        assert_eq!(fail_calls, 2 + COREAUDIO_RETRY_MAX_ATTEMPTS);
        assert_eq!(rt.playback_mode, PlaybackRunMode::CoreAudio);
    }
}
