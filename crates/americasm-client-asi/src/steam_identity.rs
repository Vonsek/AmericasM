//! Steam login tickets for the server's Steam check ([`crate::player_identity`]).
//!
//! The ticket comes from `ISteamUser::GetAuthSessionTicket` over the Steam connection
//! [`crate::steam_presence`] keeps open (app [`crate::steam_presence::STEAM_APP_ID`]); the server
//! asks Steam whose ticket it is (`ISteamUserAuth/AuthenticateUserTicket`). Steam is only called
//! on this module's own worker thread, never on the game thread. Without Steam, without a login
//! or with the Steam status switched off, one line goes to the diag log and nothing is sent.
//!
//! A ticket stays valid until it is cancelled: [`cancel`] (after the server's final answer, on
//! disconnect) calls `ISteamUser::CancelAuthTicket`, and a fresh ticket replaces the old one.

use std::time::Duration;

/// Largest ticket asked for (Steam's tickets are well below this).
pub const MAX_TICKET_BYTES: usize = 1024;
/// Time Steam needs to register a new ticket with its backend before the server can check it.
pub const SEND_DELAY: Duration = Duration::from_secs(3);
/// How long a request waits for the Steam connection to open (Steam looks every 30 s).
pub const WAIT_FOR_STEAM: Duration = Duration::from_secs(65);

/// The ticket as lowercase hex; `None` when it is empty or longer than [`MAX_TICKET_BYTES`].
#[must_use]
pub fn ticket_hex(ticket: &[u8]) -> Option<String> {
    if ticket.is_empty() || ticket.len() > MAX_TICKET_BYTES {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(ticket.len() * 2);
    for b in ticket {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0xF)] as char);
    }
    Some(out)
}

/// Makes a fresh ticket for the session `generation` (cancelling an older one) and queues it for
/// the server [`SEND_DELAY`] later. `attempt` is 0 for the first ticket, then the retry number.
pub fn request(generation: u64, attempt: u8) {
    #[cfg(all(windows, target_arch = "x86_64", not(test)))]
    imp::send(imp::Job::Request {
        generation,
        attempt,
    });
    #[cfg(not(all(windows, target_arch = "x86_64", not(test))))]
    let _ = (generation, attempt);
}

/// Cancels the current ticket, if any (on the worker thread).
pub fn cancel() {
    #[cfg(all(windows, target_arch = "x86_64", not(test)))]
    imp::send(imp::Job::Cancel);
}

#[cfg(all(windows, target_arch = "x86_64", not(test)))]
mod imp {
    use super::{MAX_TICKET_BYTES, SEND_DELAY, WAIT_FOR_STEAM, ticket_hex};
    use crate::player_identity::{EVENT_STEAM, is_current, log, queue_send};
    use americasm_scripting::ScriptValue;
    use core::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};

    pub(super) enum Job {
        Request { generation: u64, attempt: u8 },
        Cancel,
    }

    /// `ISteamClient::GetISteamUser(HSteamUser, HSteamPipe, const char *version)`: slot 5 in
    /// every ISteamClient version `steam_presence` asks for (`SteamClient016`..`021`, after
    /// CreateSteamPipe, BReleaseSteamPipe, ConnectToGlobalUser, CreateLocalUser, ReleaseUser).
    const CLIENT_GET_ISTEAMUSER: usize = 5;
    /// `ISteamUser::BLoggedOn()`: slot 1 in every version (after GetHSteamUser).
    const USER_BLOGGEDON: usize = 1;

    type GetISteamUserFn =
        unsafe extern "system" fn(*mut c_void, i32, i32, *const u8) -> *mut c_void;
    type BLoggedOnFn = unsafe extern "system" fn(*mut c_void) -> bool;
    /// `HAuthTicket GetAuthSessionTicket(void *ticket, int max, uint32 *len,
    /// const SteamNetworkingIdentity *identity)`. Versions before the identity parameter take
    /// three; the fourth (null) argument then sits in an unused register (x64 only).
    type GetAuthSessionTicketFn =
        unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut u32, *const c_void) -> u32;
    type CancelAuthTicketFn = unsafe extern "system" fn(*mut c_void, u32);

    /// An ISteamUser version and where its ticket calls sit (public Steamworks SDK
    /// `isteamuser.h`): GetHSteamUser, BLoggedOn, GetSteamID, InitiateGameConnection,
    /// TerminateGameConnection, TrackAppUsageEvent, GetUserDataFolder, StartVoiceRecording,
    /// StopVoiceRecording, GetAvailableVoice, GetVoice, DecompressVoice,
    /// GetVoiceOptimalSampleRate (0-12), then GetAuthSessionTicket (13), [GetAuthTicketForWebApi
    /// in the newest versions], BeginAuthSession, EndAuthSession, CancelAuthTicket.
    struct UserLayout {
        version: &'static [u8],
        get_ticket: usize,
        cancel: usize,
    }

    /// Asked for in this order: the versions without `GetAuthTicketForWebApi` first (their layout
    /// is the long-standing one), `SteamUser023` (with it, so CancelAuthTicket moves to 17) last.
    const USER_VERSIONS: [UserLayout; 4] = [
        UserLayout {
            version: b"SteamUser020\0",
            get_ticket: 13,
            cancel: 16,
        },
        UserLayout {
            version: b"SteamUser019\0",
            get_ticket: 13,
            cancel: 16,
        },
        UserLayout {
            version: b"SteamUser021\0",
            get_ticket: 13,
            cancel: 16,
        },
        UserLayout {
            version: b"SteamUser023\0",
            get_ticket: 13,
            cancel: 17,
        },
    ];

    /// A ticket Steam handed out, with the connection it belongs to.
    struct Ticket {
        conn: (usize, i32, i32),
        user: usize,
        cancel_slot: usize,
        handle: u32,
    }

    static JOBS: Mutex<Option<Sender<Job>>> = Mutex::new(None);

    pub(super) fn send(job: Job) {
        let Ok(mut slot) = JOBS.lock() else {
            return;
        };
        let job = match slot.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        // Nothing to cancel without a worker (it holds the only ticket).
        if matches!(job, Job::Cancel) {
            return;
        }
        // First job, or the worker ended: start it.
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("am-steam-identity".to_owned())
            .spawn(move || americasm_hook::ffi_guard("steam_identity::worker", (), || worker(rx)));
        if spawned.is_err() {
            log("steam: could not start the ticket thread");
            return;
        }
        let _ = tx.send(job);
        *slot = Some(tx);
    }

    fn worker(rx: Receiver<Job>) {
        let mut ticket: Option<Ticket> = None;
        for job in rx {
            if crate::runtime::is_detaching() {
                break;
            }
            match job {
                Job::Cancel => cancel_ticket(&mut ticket),
                Job::Request {
                    generation,
                    attempt,
                } => {
                    cancel_ticket(&mut ticket);
                    make_and_queue(&mut ticket, generation, attempt);
                }
            }
        }
        cancel_ticket(&mut ticket);
    }

    fn make_and_queue(ticket: &mut Option<Ticket>, generation: u64, attempt: u8) {
        let deadline = Instant::now() + WAIT_FOR_STEAM;
        let made = loop {
            if !is_current(generation) {
                return;
            }
            match crate::steam_presence::with_connection(new_ticket) {
                Some(result) => break result,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_secs(1)),
                None => {
                    break Err(
                        "no Steam connection (Steam not running or the Steam status is off)"
                            .to_owned(),
                    );
                }
            }
        };
        let (t, hex) = match made {
            Ok(v) => v,
            Err(e) => {
                log(&format!("steam: no ticket sent: {e}"));
                return;
            }
        };
        let bytes = hex.len() / 2;
        *ticket = Some(t);
        // Steam registers the ticket with its backend first; the session may end meanwhile.
        let until = Instant::now() + SEND_DELAY;
        while Instant::now() < until {
            if !is_current(generation) {
                cancel_ticket(ticket);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if queue_send(generation, EVENT_STEAM, vec![ScriptValue::Str(hex)]) {
            log(&format!(
                "steam: ticket ready ({bytes} bytes, attempt {attempt}), sending"
            ));
        } else {
            cancel_ticket(ticket);
        }
    }

    /// Runs with the connection held: gets ISteamUser, checks the login, makes a ticket.
    fn new_ticket(client: usize, pipe: i32, user: i32) -> Result<(Ticket, String), String> {
        // SAFETY: `client` is the live ISteamClient `steam_presence` connected with; the
        // connection is held for the whole call. Slots: see the consts above.
        unsafe {
            let this = client as *mut c_void;
            let vtable = *(this as *const *const usize);
            let get_user: GetISteamUserFn =
                core::mem::transmute(*vtable.add(CLIENT_GET_ISTEAMUSER));
            let mut found = None;
            for layout in &USER_VERSIONS {
                let iface = get_user(this, user, pipe, layout.version.as_ptr());
                if !iface.is_null() {
                    found = Some((iface, layout));
                    break;
                }
            }
            let Some((iface, layout)) = found else {
                return Err("Steam offers no known ISteamUser".to_owned());
            };
            let uvt = *(iface as *const *const usize);
            let logged_on: BLoggedOnFn = core::mem::transmute(*uvt.add(USER_BLOGGEDON));
            if !logged_on(iface) {
                return Err("Steam is not logged in".to_owned());
            }
            let get_ticket: GetAuthSessionTicketFn =
                core::mem::transmute(*uvt.add(layout.get_ticket));
            let mut buf = vec![0u8; MAX_TICKET_BYTES];
            let mut len = 0u32;
            let handle = get_ticket(
                iface,
                buf.as_mut_ptr().cast(),
                MAX_TICKET_BYTES as i32,
                &mut len,
                core::ptr::null(),
            );
            let t = Ticket {
                conn: (client, pipe, user),
                user: iface as usize,
                cancel_slot: layout.cancel,
                handle,
            };
            if handle == 0 {
                return Err("Steam gave no ticket".to_owned());
            }
            let Some(hex) = ticket_hex(&buf[..(len as usize).min(buf.len())]) else {
                let mut t = Some(t);
                cancel_on(&mut t, client, pipe, user);
                return Err(format!("Steam gave an unusable ticket ({len} bytes)"));
            };
            Ok((t, hex))
        }
    }

    fn cancel_ticket(ticket: &mut Option<Ticket>) {
        if ticket.is_none() {
            return;
        }
        // Steam closed or restarted: its tickets went with it, nothing to cancel.
        let _ = crate::steam_presence::with_connection(|c, p, u| cancel_on(ticket, c, p, u));
        if ticket.take().is_some() {
            log("steam: ticket dropped (Steam connection gone)");
        }
    }

    fn cancel_on(ticket: &mut Option<Ticket>, client: usize, pipe: i32, user: i32) {
        let Some(t) = ticket.take_if(|t| t.conn == (client, pipe, user)) else {
            return;
        };
        // SAFETY: `t.user` is the ISteamUser of this still open connection (checked above);
        // `cancel_slot` is CancelAuthTicket for its version.
        unsafe {
            let iface = t.user as *mut c_void;
            let uvt = *(iface as *const *const usize);
            let cancel: CancelAuthTicketFn = core::mem::transmute(*uvt.add(t.cancel_slot));
            cancel(iface, t.handle);
        }
        log("steam: ticket cancelled");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_hex_is_lowercase_and_bounded() {
        assert_eq!(
            ticket_hex(&[0x14, 0x00, 0xAB, 0xff]).as_deref(),
            Some("1400abff")
        );
        assert_eq!(ticket_hex(&[]), None);
        let max = vec![0xEEu8; MAX_TICKET_BYTES];
        let hex = ticket_hex(&max).unwrap();
        assert_eq!(hex.len(), 2048, "the contract's limit");
        assert!(hex.bytes().all(|b| b == b'e'));
        assert_eq!(ticket_hex(&vec![0u8; MAX_TICKET_BYTES + 1]), None);
    }
}
