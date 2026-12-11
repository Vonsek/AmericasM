//! Mutes the game's own sound while no server session is running (after a kick or a disconnect),
//! so the world it left behind is not heard behind the server browser. The game, our voice chat
//! and our UI sounds all play from this process; Windows keeps one volume per process and device,
//! and this sets its mute flag on every active output device.

use std::sync::atomic::{AtomicU8, Ordering};

/// 0 = never set, 1 = unmuted, 2 = muted: the last state asked for, to skip repeats.
static WANTED: AtomicU8 = AtomicU8::new(0);

/// Mutes or unmutes this process's sound. Returns at once; the work runs on its own thread.
pub fn set_muted(muted: bool) {
    let want = if muted { 2 } else { 1 };
    // Unmuting before anything was ever muted has nothing to undo.
    let prev = WANTED.swap(want, Ordering::AcqRel);
    if prev == want || (prev == 0 && !muted) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("americasm-mute".into())
        .spawn(move || {
            #[cfg(windows)]
            let result = unsafe { apply(muted) };
            #[cfg(not(windows))]
            let result: Result<usize, String> = Ok(0);
            match result {
                Ok(n) => {
                    crate::diag_log::log("process_audio", &format!("muted={muted} sessions={n}"))
                }
                Err(e) => {
                    crate::diag_log::log("process_audio", &format!("muted={muted} error={e}"))
                }
            }
        });
}

/// # Safety
/// Plain COM calls on a thread of its own.
#[cfg(windows)]
unsafe fn apply(muted: bool) -> Result<usize, String> {
    use windows::Win32::Media::Audio::{
        DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
        ISimpleAudioVolume, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::core::Interface;

    let pid = std::process::id();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
        let list = devices
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.to_string())?;
        let mut changed = 0;
        for d in 0..list.GetCount().map_err(|e| e.to_string())? {
            let Ok(device) = list.Item(d) else { continue };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                continue;
            };
            for s in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(s) else {
                    continue;
                };
                let Ok(control) = session.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if control.GetProcessId().ok() != Some(pid) {
                    continue;
                }
                if let Ok(volume) = session.cast::<ISimpleAudioVolume>()
                    && volume.SetMute(muted, std::ptr::null()).is_ok()
                {
                    changed += 1;
                }
            }
        }
        Ok(changed)
    }
}
