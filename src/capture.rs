use std::sync::Mutex;

use crate::{
    game,
    replay::{BufferStatus, Replay, ReplayBuffer, ReplayState},
};

/// The active replay. Set by `start`, retrieved by `stop`. None when not
/// recording.
static ACTIVE_REPLAY: Mutex<Option<Replay>> = Mutex::new(None);

/// Hand a prepared Replay to the capture pipeline. Called by `RecordingSession::start`.
pub fn start(replay: Replay) {
    *ACTIVE_REPLAY.lock().unwrap() = Some(replay);
}

/// Take the Replay back from the capture pipeline. Called by `RecordingSession::stop`.
/// Returns `None` if not currently recording.
pub fn stop() -> Option<Replay> {
    ACTIVE_REPLAY.lock().unwrap().take()
}

/// The replay buffer ("instant replay"), recording in the background while it is on.
/// Independent of `ACTIVE_REPLAY`: both can run at once.
static BUFFER: Mutex<Option<ReplayBuffer>> = Mutex::new(None);

/// Turns the replay buffer on, keeping the last `minutes`. Already on: changes the length.
pub fn buffer_start(minutes: u32) {
    let secs = minutes.max(1) as f32 * 60.0;
    let mut guard = BUFFER.lock().unwrap();
    match guard.as_ref() {
        Some(buffer) => buffer.set_keep_secs(secs),
        None => {
            log::info!("replay buffer on: keeping the last {minutes} min");
            *guard = Some(ReplayBuffer::new(secs));
        }
    }
}

/// Turns the replay buffer off and throws away what it held.
pub fn buffer_stop() {
    if BUFFER.lock().unwrap().take().is_some() {
        log::info!("replay buffer off");
    }
}

/// Saves what the buffer holds as `Replays/<name>.flk` (in the background; see
/// `buffer_status`). Does nothing if the buffer is off.
pub fn buffer_save(name: &str) -> anyhow::Result<()> {
    match BUFFER.lock().unwrap().as_mut() {
        Some(buffer) => buffer.save(name),
        None => anyhow::bail!("the replay buffer is off"),
    }
}

pub fn buffer_status() -> Option<BufferStatus> {
    BUFFER.lock().ok()?.as_ref().map(|b| b.status())
}

/// True while a recording is in progress.
pub fn is_recording() -> bool {
    ACTIVE_REPLAY.lock().map(|g| g.is_some()).unwrap_or(false)
}

pub unsafe fn on_endscene(playback: Option<&ReplayState>) {
    let mut replay_guard = ACTIVE_REPLAY.lock().unwrap();
    let mut buffer_guard = BUFFER.lock().unwrap();
    // A replay being played back is not recorded into the buffer.
    let buffering = buffer_guard.is_some() && playback.is_none();

    if replay_guard.is_none() && !buffering && playback.is_none() {
        return;
    }

    let Some(game) = game::current() else {
        return;
    };

    if replay_guard.is_some() || buffering {
        let mut frame = ReplayState::default();
        unsafe { game.capture_frame(&mut frame) };

        if let Some(replay) = replay_guard.as_mut() {
            if let Err(e) = replay.write_frame(&frame) {
                log::error!("failed to serialize replay frame: {e}");
            } else {
                log_frame(replay, &frame);
            }
        }
        if buffering {
            if let Some(buffer) = buffer_guard.as_mut() {
                if let Err(e) = buffer.push_frame(&frame) {
                    log::error!("replay buffer: {e}");
                }
            }
        }
    }
    drop(buffer_guard);

    // Playback.
    if let Some(frame) = playback {
        unsafe { game.apply_frame(frame) };
    }
}

/// How often a recording frame is logged.
const LOG_EVERY_FRAMES: u64 = 60;

fn log_frame(replay: &Replay, frame: &ReplayState) {
    if !log::log_enabled!(log::Level::Debug) || replay.frame_count() % LOG_EVERY_FRAMES != 0 {
        return;
    }
    let pos_str = frame
        .skaters
        .first()
        .map(|s| {
            let p = s.world_pos;
            format!(" pos=({:.1},{:.1},{:.1})", p[0], p[1], p[2])
        })
        .unwrap_or_default();
    let cam_str = frame
        .camera
        .map(|c| {
            let p = c.position;
            format!(" cam=({:.1},{:.1},{:.1})", p.x, p.y, p.z)
        })
        .unwrap_or_else(|| " cam=none".into());
    log::debug!(
        "[record] frame {}{}{}",
        replay.frame_count(),
        pos_str,
        cam_str
    );
}
