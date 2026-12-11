//! Two opt-in vehicle controls for mouse and keyboard, build 1.0.2.1 only
//! (RVAs from the preferred base `0x140000000`; the image's BLAKE3 hash is
//! checked, and the bytes of the one call hooked). Both are off by default:
//! the title then behaves as before.
//!
//! - Keyboard driving (`controls.ini` `keyboard_driving = 1`, or
//!   `LARP_KEYBOARD_DRIVING=1`): in the driver's seat of a car, boat or bike
//!   (not an aircraft), the move up / down keys (W / S) are the right / left
//!   triggers (gas / brake), Shift / Ctrl lean (left stick up / down), and
//!   the mouse's left / right buttons are the right / left shoulders.
//!   `gameinput::mouse` applies it; [`seat`] tells it where the player sits.
//! - Pilot-seat flight keys (`flight_*` / `flight_gear` in `controls.ini`,
//!   bound by the Classic PC controls profile, unbound by default): in the
//!   pilot's seat of a plane or helicopter the keys send the game's aircraft
//!   pad inputs (WASD / numpad pitch and roll, Q / E / numpad yaw, ...);
//!   [`seat`]'s `AircraftPilot` turns them on.
//! - No vehicle camera auto-center (`controls.ini` `vehicle_auto_center = 0`,
//!   or `LARP_VEHICLE_AUTO_CENTER=0`): the call to the follow camera's
//!   auto-center update is hooked; while the player is in a vehicle the
//!   camera is held where the player left it, its springs at rest.
//!
//! Ported (reduced) from Darner (`crates/darner-hle/src/mousehook.rs`,
//! GPL-3.0, TrustNo1; the same upstream as `crate::mousehook`): the seat read from the
//! title's entity / component state, and the auto-center bypass.

use std::cell::RefCell;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use larp_loader::callhook::{self, Regs};

use crate::modules::gameinput::mouse::{self, AutoCenterMode};

/// The first 16 hex digits of build 1.0.2.1's BLAKE3 hash.
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;

/// The follow camera's call to its auto-center update
/// (`0x1407c5ee1: call 0x140b69900`).
const AUTO_CENTER_CALL_SITE: usize = 0x007c_5ee1;
const AUTO_CENTER_UPDATE: usize = 0x00b6_9900;
/// `camInterface` camera director globals (`0x145715680`, `0x144e747b0`, `0x1450ea1c0`):
/// - `CAM_GAMEPLAY_DIRECTOR` (`0x099f_ece8`): `camGameplayDirector` (`0x3e9ed27f`)
/// - `CAM_CINEMATIC_DIRECTOR` (`0x098c_1470`): `camCinematicDirector` (`0xd9b9a56e`)
/// - `CAM_CINEMATIC_ALT_DIRECTOR` (`0x098c_1478`): secondary cinematic director (`0xfe7349f3`)
/// - `CAM_DOMINANT_DIRECTOR` (`0x098c_14e8`): `camInterface::ms_DominantRenderedDirector`
const CAM_GAMEPLAY_DIRECTOR: usize = 0x099f_ece8;
const CAM_CINEMATIC_DIRECTOR: usize = 0x098c_1470;
const CAM_CINEMATIC_ALT_DIRECTOR: usize = 0x098c_1478;
const CAM_DOMINANT_DIRECTOR: usize = 0x098c_14e8;
/// `camBaseDirector::m_RenderState` (`0=rendering, 1=in, 2=out, 3=not rendering`; `0x1401a1f1c`, `0x1420096c3`).
const CAM_DIR_RENDER_STATE_OFF: u64 = 0x258;
const CAM_DIR_PAUSED_OFF: u64 = 0x25e;
/// In `auto` mode, hold the vehicle camera free for 1.5 s after mouse motion,
/// then let the title smoothly auto-center behind the vehicle.
const AUTO_CENTER_IDLE_DELAY_US: u64 = 1_500_000;

const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_PED: u8 = 3;
const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;
/// The vehicle's model info (`[veh + 0x20]`): `(u8 [+0x99] & 7) == 5` is a
/// vehicle's; `u32 [+0x1dc]` its type (1 plane, 5 helicopter, 6 blimp).
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const VEH_MODEL_TYPE_OFF: u64 = 0x1dc;
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62;
/// The peds' component table: stride (u32), map (*u16), pools.
const PED_COMP_STRIDE: usize = 0x0abb_eecc;
const PED_COMP_MAP: usize = 0x0abb_eed8;
const PED_COMP_POOLS: usize = 0x0abb_eee8;
const PED_COMP_VEH_ALT: usize = 0x46;
const PED_COMP_VEHICLE: usize = 0x47;
const PED_COMP_WEAPON: usize = 0x4b;
const PED_WEAPON_HASH_OFF: u64 = 0x1714;
const WEAPON_UNARMED_HASH: u32 = 0xa271_9263;
const PED_IN_VEHICLE_BIT: u32 = 0x20;
/// The ped pool, and the entity pools' ped entry.
const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;
/// The per-entity-type component registry; `+0x77` the seat component's slot.
const GLOBAL_COMP_REGISTRY: usize = 0x0abb_f3b0;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;

/// The image, once it is known to be build 1.0.2.1 and a feature is on (0: off).
static BASE: AtomicUsize = AtomicUsize::new(0);
static AC_AFTER: AtomicUsize = AtomicUsize::new(0);
static AC_HOOKED: AtomicBool = AtomicBool::new(false);
/// What `controls.ini` / the menu ask for now (live).
static KEYBOARD_DRIVING: AtomicBool = AtomicBool::new(false);
/// The image is build 1.0.2.1 and its base is known: the seat can be read.
static BUILD_OK: AtomicBool = AtomicBool::new(false);
static AUTO_CENTER_MODE: AtomicU8 = AtomicU8::new(AutoCenterMode::On as u8);
static LAST_MOUSE_MOVE_US: AtomicU64 = AtomicU64::new(0);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

/// Records live mouse motion for `vehicle_auto_center = auto` (1.5 s hold).
pub fn note_mouse_motion() {
    if AC_HOOKED.load(Ordering::Relaxed)
        && AUTO_CENTER_MODE.load(Ordering::Relaxed) == AutoCenterMode::Auto as u8
    {
        LAST_MOUSE_MOVE_US.store(now_us(), Ordering::Relaxed);
    }
}

/// Whether the vehicle camera auto-center call hook is installed (`F8` cycling available).
pub fn auto_center_hook_active() -> bool {
    AC_HOOKED.load(Ordering::Relaxed)
}

fn should_bypass_auto_center_at(mode: AutoCenterMode, last_move_us: u64, now: u64) -> bool {
    match mode {
        AutoCenterMode::Off => true,
        AutoCenterMode::On => false,
        AutoCenterMode::Auto => {
            last_move_us != 0 && now.saturating_sub(last_move_us) < AUTO_CENTER_IDLE_DELAY_US
        }
    }
}

fn should_bypass_auto_center() -> bool {
    let mode = AutoCenterMode::from_u8(AUTO_CENTER_MODE.load(Ordering::Relaxed));
    should_bypass_auto_center_at(mode, LAST_MOUSE_MOVE_US.load(Ordering::Relaxed), now_us())
}

/// Updates the live vehicle camera auto-center mode (used by `F10 -> Controls`).
pub fn set_auto_center_mode(mode: AutoCenterMode) {
    AUTO_CENTER_MODE.store(mode as u8, Ordering::Release);
}

/// Cycles vehicle camera auto-center mode live (`F8`: `auto -> off -> on -> auto`).
pub fn cycle_auto_center() -> AutoCenterMode {
    let mut cur = AUTO_CENTER_MODE.load(Ordering::Acquire);
    let next = loop {
        let next_mode = match AutoCenterMode::from_u8(cur) {
            AutoCenterMode::Auto => AutoCenterMode::Off,
            AutoCenterMode::Off => AutoCenterMode::On,
            AutoCenterMode::On => AutoCenterMode::Auto,
        };
        match AUTO_CENTER_MODE.compare_exchange_weak(
            cur,
            next_mode as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break next_mode,
            Err(observed) => cur = observed,
        }
    };
    tracing::info!(
        mode = next.as_str(),
        "vehicle controls: camera auto-center cycled (F8)"
    );
    next
}

thread_local! {
    /// Auto-center updates under way on this thread, bypassed:
    /// `(real_ret, auto_center, heading, pitch)`.
    static AC_CALLS: RefCell<Vec<(u64, u64, f32, f32)>> = const { RefCell::new(Vec::new()) };
}

/// Where the local player sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Seat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn ptr_ok_u16(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
}

/// Keyboard driving is on (and the build known).
pub fn keyboard_driving() -> bool {
    BUILD_OK.load(Ordering::Acquire) && KEYBOARD_DRIVING.load(Ordering::Relaxed)
}

/// Turns keyboard driving on or off live (`F10 -> Controls`); it works once the build is known.
pub fn set_keyboard_driving(on: bool) {
    KEYBOARD_DRIVING.store(on, Ordering::Relaxed);
}

/// Turns on what `controls.ini` / the environment ask for, if the image is
/// build 1.0.2.1 (`blake3_hex`).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(blake3_hex: &str, base: usize) {
    let driving = mouse::keyboard_driving_wanted();
    let ac_mode = mouse::vehicle_auto_center_mode();
    let hook_auto_center = ac_mode != AutoCenterMode::On || crate::mousehook::active();
    let weapon_read = mouse::weapon_read_wanted();
    let flight_keys = mouse::flight_keys_wanted();
    if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        if driving || hook_auto_center || weapon_read || flight_keys {
            tracing::warn!(
                "vehicle controls: not for this build, keyboard driving and the auto-center switch stay off"
            );
        }
        return;
    }
    // (Always for this build, so that keyboard driving can be turned on from the menu while
    // playing: the seat is read only where a feature that needs it is on.)
    BASE.store(base, Ordering::Release);
    BUILD_OK.store(true, Ordering::Release);
    AUTO_CENTER_MODE.store(ac_mode as u8, Ordering::Release);
    if driving {
        tracing::info!(
            "vehicle controls: keyboard driving on (W / S are gas / brake at the wheel)"
        );
    }
    if hook_auto_center {
        // SAFETY: the caller's promise.
        unsafe { install_auto_center(base, ac_mode) };
    }
}

/// # Safety
/// As [`install`].
unsafe fn install_auto_center(base: usize, mode: AutoCenterMode) {
    let stub = match callhook::after_stub(ac_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "vehicle controls: auto-center not hooked (after_stub failed)");
            return;
        }
    };
    AC_AFTER.store(stub, Ordering::Relaxed);
    // SAFETY: the caller's promise; `redirect_call` checks the 5 bytes are
    // that call before it writes anything.
    match unsafe {
        callhook::redirect_call(
            base + AUTO_CENTER_CALL_SITE,
            base + AUTO_CENTER_UPDATE,
            ac_entered,
        )
    } {
        Ok(()) => {
            AC_HOOKED.store(true, Ordering::Release);
            tracing::info!(
                mode = mode.as_str(),
                "vehicle controls: camera auto-center hook installed (F8 cycles auto/off/on)"
            );
        }
        Err(e) => {
            tracing::warn!(error = %e, "vehicle controls: auto-center call not hooked, the title's auto-center stays")
        }
    }
}

/// Before the auto-center update `(rcx = auto_center, dl = flag)`: when it is
/// to be bypassed, the heading / pitch it follows now are kept and its
/// return taken, so [`ac_returned`] can put them back.
unsafe extern "C" fn ac_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let Ok(Some((h, p))) = std::panic::catch_unwind(|| auto_center_state(regs.rcx, regs.rdx))
    else {
        return;
    };
    AC_CALLS.with(|c| c.borrow_mut().push((regs.ret, regs.rcx, h, p)));
    regs.ret = AC_AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn ac_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, ac, h, p)) = AC_CALLS.with(|c| c.borrow_mut().pop()) else {
        crate::hook_return_lost("the vehicle camera auto-center hook (vehicle)");
    };
    // SAFETY: the after stub's return-address slot on the stack.
    unsafe { *slot = ret };
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `ac` was checked in `auto_center_state` for this call.
        unsafe { hold(ac, h, p) };
    });
}

/// The heading / pitch the auto-center at `ac` follows, when its update is
/// to be bypassed (flag 0, the player in a vehicle).
fn auto_center_state(ac: u64, flag: u64) -> Option<(f32, f32)> {
    if !should_bypass_auto_center() || (flag & 0xff) != 0 || !ptr_ok(ac) || seat() == Seat::None {
        return None;
    }
    // SAFETY: `ac + 0xd8` / `ac + 0xe0` hold pointers to the current heading
    // and pitch (the auto-center's layout in 1.0.2.1), each checked.
    let (h, p) = unsafe {
        let h_ptr = ((ac + 0xd8) as *const u64).read_unaligned();
        let p_ptr = ((ac + 0xe0) as *const u64).read_unaligned();
        if !ptr_ok(h_ptr) || !ptr_ok(p_ptr) {
            return None;
        }
        (
            (h_ptr as *const f32).read_unaligned(),
            (p_ptr as *const f32).read_unaligned(),
        )
    };
    (h.is_finite() && p.is_finite()).then_some((h, p))
}

/// A damped spring (0x1c bytes) at rest at `val`.
///
/// # Safety
/// `spring` is one.
unsafe fn reset_spring(spring: *mut u8, val: f32) {
    // SAFETY: the caller's.
    unsafe {
        spring.cast::<f32>().write_unaligned(val);
        spring.add(0x04).cast::<f32>().write_unaligned(0.0);
        spring.add(0x10).cast::<f32>().write_unaligned(val);
        spring.add(0x18).cast::<f32>().write_unaligned(1.0);
    }
}

/// The auto-center's outputs held at `(h, p)`, its springs at rest.
///
/// # Safety
/// `ac` is the live auto-center whose update just returned.
unsafe fn hold(ac: u64, h: f32, p: f32) {
    let out = [h, p, 0.0f32, 0.0f32];
    // SAFETY: the caller's; the output pointer is checked before use.
    unsafe {
        let out_ptr = ((ac + 0xe8) as *const u64).read_unaligned();
        if ptr_ok(out_ptr) {
            (out_ptr as *mut [f32; 4]).write_unaligned(out);
        }
        let a = ac as *mut u8;
        a.add(0xf0).cast::<[f32; 4]>().write_unaligned(out);
        reset_spring(a.add(0x48), 0.0);
        reset_spring(a.add(0x64), 0.0);
        reset_spring(a.add(0x80), h);
        reset_spring(a.add(0x9c), p);
        a.add(0x178).cast::<f32>().write_unaligned(0.0);
    }
}

/// The title is in play: no front end, pause or map, and a local player.
fn in_play(base: usize) -> bool {
    if crate::mapmouse::is_map_active() {
        return false;
    }
    // SAFETY: `.data` globals of the 1.0.2.1 image.
    unsafe {
        *((base + UI_FRONTEND_ACTIVE) as *const u8) == 0
            && *((base + USER_PAUSE) as *const u8) == 0
            && *((base + MENU_PAUSE) as *const u8) == 0
            && *((base + SYS_PAUSE) as *const u8) == 0
            && ((base + LOCAL_PLAYER) as *const u64).read_unaligned() != 0
    }
}

/// Lets [`seat`], [`playing`] and [`is_cinematic_camera_active`] read the
/// image at `base` for a reader that is not one of this module's options
/// (`crate::fov`).
///
/// # Safety
/// `base` is the mapped build 1.0.2.1 image.
pub unsafe fn know_image(base: usize) {
    BASE.store(base, Ordering::Release);
}

/// The title is in play: no front end, pause or map.
pub fn playing() -> bool {
    let base = BASE.load(Ordering::Acquire);
    base != 0 && in_play(base)
}

/// Where the local player sits: none on foot, out of play, or when neither
/// feature nor another reader ([`know_image`]) is on.
pub fn seat() -> Seat {
    static LAST: AtomicU8 = AtomicU8::new(0);
    let base = BASE.load(Ordering::Acquire);
    let reason;
    let mut ped_handle = 0u32;
    let mut vehicle_handle = 0u32;
    let seat = if base == 0 {
        reason = "hook_not_installed";
        Seat::None
    } else if !in_play(base) {
        reason = "not_in_play";
        Seat::None
    } else {
        // SAFETY: the 1.0.2.1 image's local player, then its entity state,
        // each pointer checked before it is read through.
        unsafe {
            let player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
            if !ptr_ok(player) {
                reason = "invalid_local_player";
                Seat::None
            } else {
                ped_handle = ((player + 0x9c) as *const u32).read_unaligned();
                match vehicle_ped_is_in(base, player, ped_handle) {
                    None => {
                        reason = "no_vehicle_component_or_invalid_ped_handle";
                        Seat::None
                    }
                    Some(veh) => {
                        vehicle_handle = ((veh + 0x9c) as *const u32).read_unaligned();
                        if is_driver_of(base, veh, player) {
                            reason = "driver";
                            if is_aircraft(veh) {
                                Seat::AircraftPilot
                            } else {
                                Seat::Driver
                            }
                        } else {
                            reason = "not_driver_or_seat_component_unavailable";
                            Seat::Passenger
                        }
                    }
                }
            }
        }
    };
    let code = seat as u8;
    if LAST.swap(code, Ordering::Relaxed) != code {
        // Info, not debug: a release build caps play.log at info however
        // LARP_LOG is set, and the input reports that need this line (seat
        // changes between driver and passenger, #5931/#1262) can only read
        // it from a stock zip-logs. It fires only on change, so volume is a
        // handful of lines per session.
        tracing::info!(
            ?seat,
            reason,
            ped_handle = %format!("{ped_handle:#010x}"),
            vehicle_handle = %format!("{vehicle_handle:#010x}"),
            "vehicle controls: seat changed"
        );
    }
    seat
}

/// The player's control (`0x14ab778d0`): its action records (`+0x308`, 0x160
/// bytes each), its control scheme (u8 `+0x2a45`), and each input's binding
/// (`+0x2a50 + 4 * id`: u16 record index, u8 the scheme it is bound in), as the
/// title resolves them (`0x14501bdd0`; truekeys, github.com/FiveNine/truekeys).
/// The title's input table (`.rdata`): each input's joaat name hash, in input order.
const PAD_ONE: usize = 0x0ab7_78d0;
const PAD_ACTIONS: usize = 0x308;
const PAD_SCHEME: usize = 0x2a45;
const PAD_BINDINGS: usize = 0x2a50;
const ACTION_SIZE: u64 = 0x160;
const INPUTS: usize = 0x35a;
const INPUT_TABLE: usize = 0x0619_1240;
/// An action record: its mappings' count (u32 `+0x04`) and list (`+0x08`, a
/// pointer each), its name hash (u32 `+0x128`, the input table's). A mapping is
/// live while its byte `+0x41` is 1: the title turns on the mappings of the
/// inputs the player's state reads (on foot, at a car's wheel, as a passenger,
/// in the hospital wheelchair, ...). Layout as in truekeys
/// (`docs/research/native-input-notes.md`, `action_active`).
const ACTION_MAPPING_COUNT_OFF: u64 = 0x04;
const ACTION_MAPPINGS_OFF: u64 = 0x08;
const ACTION_NAME_HASH_OFF: u64 = 0x128;
const MAPPING_LIVE_OFF: u64 = 0x41;
/// More mappings than this: not an action record.
const MOST_MAPPINGS: u32 = 16;

/// Each seat's own inputs (numbers in the title's input table): its keys stand
/// while the title reads one of them. At the wheel the gas and brake of a car,
/// boat (and rowing boat), submarine and bicycle (a bicycle is a driver's seat
/// here): not the hospital wheelchair's, a car to the vehicle's type (0) with
/// inputs of its own (its push and handbrake, `VEH_WHEELCHAIR_ACCELERATE` /
/// `_HANDBRAKE` 0x12e / 0x12f; the left stick, and the guns as a passenger's,
/// `VEH_PASSENGER_AIM` / `_ATTACK`, on the triggers).
const DRIVER_INPUTS: [usize; 14] = [
    0x0a5, // VEH_ACCELERATE
    0x0a6, // VEH_BRAKE
    0x0f9, // VEH_SUB_THROTTLE_UP
    0x0fa, // VEH_SUB_THROTTLE_DOWN
    0x0ff, // VEH_PUSHBIKE_PEDAL
    0x100, // VEH_PUSHBIKE_PEDAL_ALT
    0x101, // VEH_PUSHBIKE_SPRINT
    0x103, // VEH_PUSHBIKE_FRONT_BRAKE
    0x104, // VEH_PUSHBIKE_REAR_BRAKE
    0x115, // VEH_BOAT_ACCELERATE
    0x116, // VEH_OAR_DRIVEN_BOAT_ACCELERATE
    0x118, // VEH_BOAT_BRAKE
    0x125, // VEH_CAR_ACCELERATE
    0x126, // VEH_CAR_BRAKE
];
/// An aircraft's throttle, rudder, pitch and roll.
const PILOT_INPUTS: [usize; 12] = [
    0x0b2, // VEH_FLY_THROTTLE_UP
    0x0b3, // VEH_FLY_THROTTLE_DOWN
    0x0b4, // VEH_PLANE_THROTTLE_UP
    0x0b5, // VEH_PLANE_THROTTLE_DOWN
    0x0b6, // VEH_FLY_YAW_LEFT
    0x0b7, // VEH_FLY_YAW_RIGHT
    0x0b8, // VEH_PLANE_YAW_LEFT
    0x0b9, // VEH_PLANE_YAW_RIGHT
    0x0da, // VEH_FLY_ROLL_LR
    0x0dd, // VEH_PLANE_ROLL_LR
    0x0e0, // VEH_FLY_PITCH_UD
    0x0e3, // VEH_PLANE_PITCH_UD
];

fn seat_inputs(seat: Seat) -> &'static [usize] {
    match seat {
        Seat::Driver => &DRIVER_INPUTS,
        Seat::AircraftPilot => &PILOT_INPUTS,
        Seat::None | Seat::Passenger => &[],
    }
}

/// Input `id`'s action record in the control at `pad`: `None` when it is not
/// bound in the control's scheme.
///
/// # Safety
/// `pad` is the title's control (or memory laid out like one).
unsafe fn action_at(pad: usize, id: usize) -> Option<u64> {
    if id >= INPUTS {
        return None;
    }
    // SAFETY: the caller's control; plain reads.
    unsafe {
        let actions = ((pad + PAD_ACTIONS) as *const u64).read_unaligned();
        let scheme = ((pad + PAD_SCHEME) as *const u8).read();
        let binding = pad + PAD_BINDINGS + 4 * id;
        let index = (binding as *const u16).read_unaligned();
        let binding_scheme = ((binding + 2) as *const u8).read();
        if !ptr_ok(actions) || index == 0 || binding_scheme == 0 || binding_scheme != scheme {
            return None;
        }
        Some(actions + u64::from(index) * ACTION_SIZE)
    }
}

/// Whether input `id` is live in the control at `pad` (`table` the input
/// table): `None` when its record cannot be read as one (not bound in the
/// control's scheme, its name hash not the input's).
///
/// # Safety
/// `pad` and `table` are the title's control and input table (or memory laid
/// out like them); the pointers in them are checked before they are read
/// through.
unsafe fn input_live_at(pad: usize, table: usize, id: usize) -> Option<bool> {
    // SAFETY: the caller's control; the action record and its mappings are
    // pointer-checked before each read through them.
    unsafe {
        let action = action_at(pad, id)?;
        let hash = ((action + ACTION_NAME_HASH_OFF) as *const u32).read_unaligned();
        let want = ((table + 4 * id) as *const u32).read_unaligned();
        if hash != want {
            static TOLD: AtomicBool = AtomicBool::new(false);
            if !TOLD.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    id = format_args!("{id:#x}"),
                    hash = format_args!("{hash:#010x}"),
                    want = format_args!("{want:#010x}"),
                    "vehicle controls: an input's record is not the input's (its name hash); the seats' keys stand as before"
                );
            }
            return None;
        }
        let count = ((action + ACTION_MAPPING_COUNT_OFF) as *const u32).read_unaligned();
        if count == 0 {
            return Some(false);
        }
        let list = ((action + ACTION_MAPPINGS_OFF) as *const u64).read_unaligned();
        if count > MOST_MAPPINGS || !ptr_ok(list) {
            return None;
        }
        let live = (0..u64::from(count)).any(|i| {
            let mapping = ((list + 8 * i) as *const u64).read_unaligned();
            ptr_ok(mapping) && ((mapping + MAPPING_LIVE_OFF) as *const u8).read() == 1
        });
        Some(live)
    }
}

/// One live: live. Else not live if any was read, unknown if none was.
fn any_live(reads: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let mut read = false;
    for live in reads {
        match live {
            Some(true) => return Some(true),
            Some(false) => read = true,
            None => {}
        }
    }
    read.then_some(false)
}

/// Whether the title runs `seat`'s own controls now: one of its inputs
/// ([`DRIVER_INPUTS`], [`PILOT_INPUTS`]) live. `Some(false)` in a seat the
/// title drives some other way (the hospital wheelchair); `None` on foot, as a
/// passenger, or when it cannot be read.
pub fn seat_controls_live(seat: Seat) -> Option<bool> {
    let inputs = seat_inputs(seat);
    let base = BASE.load(Ordering::Acquire);
    if inputs.is_empty() || base == 0 || !in_play(base) {
        return None;
    }
    // SAFETY: the 1.0.2.1 image's control and input table (`.data`, `.rdata`).
    any_live(
        inputs
            .iter()
            .map(|&id| unsafe { input_live_at(base + PAD_ONE, base + INPUT_TABLE, id) }),
    )
}

/// The seat whose keys apply, given whether the title runs its controls
/// (`live`): `seat` while they run or cannot be read, `Seat::None` (the on-foot
/// keys) the moment they do not. No timer: while the title reads none of the
/// seat's inputs a key sent as one of them would do nothing.
pub(crate) fn keys_seat_of(seat: Seat, live: Option<bool>) -> Seat {
    if live == Some(false) {
        Seat::None
    } else {
        seat
    }
}

/// The seat whose keys the mouse & keyboard layer reads (`seat` as [`seat`]
/// gave it): the seat while the title runs that seat's own controls, else the
/// on-foot keys. The title, not the vehicle's type, says how a seat is driven:
/// in the hospital wheelchair (a car's type) the player is its driver, but the
/// title reads no gas or brake there: the wheelchair's own push, the left stick
/// and a passenger's guns (the triggers), which the on-foot keys press.
pub fn keys_seat(seat: Seat) -> Seat {
    static LAST: AtomicU8 = AtomicU8::new(0xff);
    let live = seat_controls_live(seat);
    let keys = keys_seat_of(seat, live);
    let code = (seat as u8) << 4 | keys as u8;
    if LAST.swap(code, Ordering::Relaxed) != code && seat != Seat::None {
        tracing::info!(
            ?seat,
            ?live,
            keys = ?keys,
            "vehicle controls: the seat's keys while the title runs its own controls (gas, brake, throttle), else the on-foot keys"
        );
    }
    keys
}

unsafe fn director_rendering(dir: u64, dominant: u64) -> bool {
    if !ptr_ok(dir) {
        return false;
    }
    if dir == dominant {
        return true;
    }
    // SAFETY: `dir` is a pointer-checked `camBaseDirector*` from `.data`; `+0x258` is
    // `m_RenderState` (`< 3` = rendering / blending) and `+0x25e` is `m_Paused` (`0x1420096c3`).
    unsafe {
        let render_state = ((dir + CAM_DIR_RENDER_STATE_OFF) as *const u32).read_unaligned();
        let paused = ((dir + CAM_DIR_PAUSED_OFF) as *const u8).read();
        paused == 0 && render_state < 3
    }
}

unsafe fn cinematic_camera_active_in(base: usize) -> (bool, &'static str) {
    // SAFETY: caller guarantees `base` points to the validated v1.0.2.1 image
    // (or a test arena covering all director pointer slots).
    unsafe {
        let dominant = ((base + CAM_DOMINANT_DIRECTOR) as *const u64).read_unaligned();
        let gameplay = ((base + CAM_GAMEPLAY_DIRECTOR) as *const u64).read_unaligned();
        let cin_a = ((base + CAM_CINEMATIC_DIRECTOR) as *const u64).read_unaligned();
        let cin_b = ((base + CAM_CINEMATIC_ALT_DIRECTOR) as *const u64).read_unaligned();
        if director_rendering(cin_a, dominant) {
            (true, "cinematic_1470")
        } else if director_rendering(cin_b, dominant) {
            (true, "cinematic_1478")
        } else if ptr_ok(dominant) && ptr_ok(gameplay) && dominant != gameplay {
            (true, "non_gameplay")
        } else {
            (false, "gameplay")
        }
    }
}

/// Returns `true` when the title's Cinematic Camera (or another non-gameplay camera
/// director) is rendering (`0x144e747b0`, `0x1420096c3`, `0x14123ede3`).
pub fn is_cinematic_camera_active() -> bool {
    static LAST: AtomicBool = AtomicBool::new(false);
    let base = BASE.load(Ordering::Acquire);
    let (active, director) = if base == 0 || !in_play(base) {
        (false, "inactive")
    } else {
        // SAFETY: `BASE` is set only for build 1.0.2.1; all director globals lie in `.data`.
        unsafe { cinematic_camera_active_in(base) }
    };
    if LAST.swap(active, Ordering::Relaxed) != active {
        // Info for the same reason as the seat line above: the change-only
        // camera state is what #5931-class input reports need from a
        // release zip-logs, and it fires once per toggle, not per frame.
        tracing::info!(cinematic = active, director, "vehicle controls: cinematic camera changed");
    }
    active
}

/// # Safety
/// `map` and `pools` may be any values.
unsafe fn ecs_slot_ptr_with_size(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<(u64, u64)> {
    if ent_idx == INVALID_HANDLE_IDX as usize
        || !(1..=512).contains(&stride)
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    // SAFETY: pointer-shaped tables, the component below the stride.
    unsafe {
        let slot = (map as *const u16)
            .add(ent_idx * stride + comp_id)
            .read_unaligned();
        if slot == 0xffff {
            return None;
        }
        let pool_base = ((pools + (comp_id * 16) as u64) as *const u64).read_unaligned();
        let elem_size = ((pools + (comp_id * 16 + 8) as u64) as *const u64).read_unaligned();
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some((comp, elem_size))
    }
}

/// # Safety
/// `map` and `pools` may be any values.
unsafe fn ecs_slot_ptr(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<u64> {
    // SAFETY: forwarded to `ecs_slot_ptr_with_size`.
    unsafe { ecs_slot_ptr_with_size(ent_idx, stride, map, pools, comp_id).map(|(ptr, _)| ptr) }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_comp_with_size(base: usize, ped_handle: u32, comp_id: usize) -> Option<(u64, u64)> {
    if (ped_handle & 0x003e_0000) != 0x0006_0000 {
        return None;
    }
    // SAFETY: `.data` globals of the image.
    unsafe {
        let stride = ((base + PED_COMP_STRIDE) as *const u32).read_unaligned() as usize;
        let map = ((base + PED_COMP_MAP) as *const u64).read_unaligned();
        let pools = ((base + PED_COMP_POOLS) as *const u64).read_unaligned();
        ecs_slot_ptr_with_size(
            (ped_handle & INVALID_HANDLE_IDX) as usize,
            stride,
            map,
            pools,
            comp_id,
        )
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_comp(base: usize, ped_handle: u32, comp_id: usize) -> Option<u64> {
    // SAFETY: forwarded to `ped_comp_with_size`.
    unsafe { ped_comp_with_size(base, ped_handle, comp_id).map(|(ptr, _)| ptr) }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    // SAFETY: the ped pool (a `.data` global), its fields pointer-checked.
    unsafe {
        let mut pool = ((base + PED_POOL) as *const u64).read_unaligned();
        if !ptr_ok(pool) {
            pool = ((base + ENTITY_POOL_PED) as *const u64).read_unaligned();
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = (pool as *const u64).read_unaligned();
        let elem_size = u64::from(((pool + 0x08) as *const u32).read_unaligned());
        let flags_ptr = ((pool + 0x28) as *const u64).read_unaligned();
        let occ_mask = ((pool + 0x30) as *const u32).read_unaligned();
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = ((flags_ptr + u64::from(idx) * 4) as *const u32).read_unaligned();
        if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        (ptr_ok(ped) && ((ped + 0x30) as *const u8).read() == ENTITY_TYPE_PED).then_some(ped)
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image; `player` a checked pointer.
unsafe fn vehicle_ped_is_in(base: usize, player: u64, ped_handle: u32) -> Option<u64> {
    // SAFETY: the player checked a ped, then its vehicle components.
    unsafe {
        if ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return None;
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEHICLE) {
            let flags = ((comp + 0x10) as *const u32).read_unaligned();
            let veh = ((comp + 0x898) as *const u64).read_unaligned();
            if flags & PED_IN_VEHICLE_BIT != 0
                && ptr_ok(veh)
                && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE
            {
                return Some(veh);
            }
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEH_ALT)
            && ((comp + 0xdb2) as *const u8).read() & 1 != 0
        {
            let veh = ((comp + 0xda0) as *const u64).read_unaligned();
            if ptr_ok(veh) && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE {
                return Some(veh);
            }
        }
        None
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn veh_seat_comp(base: usize, veh_handle: u32) -> Option<u64> {
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return None;
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
    // SAFETY: the registry, in the image's `.data` (32 entries).
    unsafe {
        let reg = base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = ((reg + 0x14) as *const u32).read_unaligned() as usize;
        let comp_slot = ((reg + VEH_SEAT_COMP_SLOT_OFF) as *const u8).read() as usize;
        if comp_slot == 0xff {
            return None;
        }
        let map = ((reg + 0x20) as *const u64).read_unaligned();
        let pools = ((reg + 0x30) as *const u64).read_unaligned();
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_slot)
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image; `veh` a checked vehicle.
unsafe fn is_driver_of(base: usize, veh: u64, player: u64) -> bool {
    // SAFETY: the vehicle's seat manager (`seat_comp + 0x40`) and its driver's ped.
    unsafe {
        let veh_handle = ((veh + 0x9c) as *const u32).read_unaligned();
        let Some(seat_comp) = veh_seat_comp(base, veh_handle) else {
            return false;
        };
        let seat_mgr = seat_comp + 0x40;
        let driver_seat = (seat_mgr as *const u8).read() as usize;
        if driver_seat > 0x0f {
            return false;
        }
        let ped_ref = ((seat_mgr + 0x44 + (driver_seat * 4) as u64) as *const u32).read_unaligned();
        ped_from_pool_ref(base, ped_ref) == Some(player)
    }
}

/// # Safety
/// `veh` may be any value.
unsafe fn is_aircraft(veh: u64) -> bool {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return false;
    }
    // SAFETY: the vehicle's model info, pointer-checked.
    unsafe {
        let model_info = ((veh + 0x20) as *const u64).read_unaligned();
        if !ptr_ok(model_info)
            || ((model_info + 0x99) as *const u8).read() & MODEL_TYPE_MASK != MODEL_TYPE_VEHICLE
        {
            return false;
        }
        let veh_type = ((model_info + VEH_MODEL_TYPE_OFF) as *const u32).read_unaligned();
        veh_type <= 6 && (VEH_TYPE_AIRCRAFT_MASK >> veh_type) & 1 != 0
    }
}

/// # Safety
/// `base` must point to a validated build 1.0.2.1 image (or synthetic test arena
/// covering `.data` slots `LOCAL_PLAYER` and `PED_COMP_*`).
unsafe fn equipped_weapon_hash_in(base: usize) -> Option<u32> {
    // SAFETY: caller guarantees `base` has valid `.data` slots; all dereferenced
    // pointers pass `ptr_ok`, entity type, and `elem_size` bounds checks.
    unsafe {
        let player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
        if !ptr_ok(player) || ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return None;
        }
        let ped_handle = ((player + 0x9c) as *const u32).read_unaligned();
        let (comp, elem_size) = ped_comp_with_size(base, ped_handle, PED_COMP_WEAPON)?;
        if elem_size < PED_WEAPON_HASH_OFF + 4 {
            return None;
        }
        Some(((comp + PED_WEAPON_HASH_OFF) as *const u32).read_unaligned())
    }
}

/// Returns the local player's currently equipped weapon hash from ECS component
/// `0x4b` (`+0x1714`), or `None` when out of play or on unsupported builds.
pub fn equipped_weapon_hash() -> Option<u32> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !in_play(base) {
        return None;
    }
    // SAFETY: `BASE` is set only for build 1.0.2.1 and `in_play` verified active gameplay.
    unsafe { equipped_weapon_hash_in(base) }
}

/// Returns `Some(true)` when the local player is unarmed (`WEAPON_UNARMED`),
/// `Some(false)` when holding a weapon, or `None` when unknown / out of play.
pub fn is_unarmed() -> Option<bool> {
    static LAST: AtomicU8 = AtomicU8::new(u8::MAX);
    let unarmed = equipped_weapon_hash().map(|h| h == WEAPON_UNARMED_HASH);
    let code = match unarmed {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    if LAST.swap(code, Ordering::Relaxed) != code {
        tracing::debug!(?unarmed, "vehicle controls: local player unarmed state changed");
    }
    unarmed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u64(buf: &mut [u8], off: usize, val: u64) {
        buf[off..off + 8].copy_from_slice(&val.to_ne_bytes());
    }

    fn write_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_ne_bytes());
    }

    /// A zeroed, 8-byte aligned buffer of at least `bytes`.
    fn arena(bytes: usize) -> Vec<u64> {
        vec![0u64; bytes.div_ceil(8)]
    }

    fn put<T: Copy>(buf: &mut [u64], at: usize, value: T) {
        // SAFETY: the test's own buffer, `at` inside it.
        unsafe { (buf.as_mut_ptr().cast::<u8>().add(at) as *mut T).write_unaligned(value) };
    }

    /// A control laid out as the title's: input `id` bound to action record 3,
    /// its name hash `hash` (the table's is `0x5b9f_d4e2`, `VEH_ACCELERATE`),
    /// its mappings' live bytes `live`.
    struct Control {
        pad: Vec<u64>,
        table: Vec<u64>,
        _actions: Vec<u64>,
        _list: Vec<u64>,
        _mappings: Vec<Vec<u64>>,
    }

    fn control(id: usize, hash: u32, live: &[u8]) -> Control {
        let mut mappings: Vec<Vec<u64>> = live.iter().map(|_| arena(0x60)).collect();
        for (m, &l) in mappings.iter_mut().zip(live) {
            put(m, MAPPING_LIVE_OFF as usize, l);
        }
        let mut list = arena(8 * live.len().max(1));
        for (i, m) in mappings.iter().enumerate() {
            put(&mut list, 8 * i, m.as_ptr() as u64);
        }
        let mut actions = arena(4 * ACTION_SIZE as usize);
        let record = 3 * ACTION_SIZE as usize;
        put(
            &mut actions,
            record + ACTION_MAPPING_COUNT_OFF as usize,
            live.len() as u32,
        );
        put(
            &mut actions,
            record + ACTION_MAPPINGS_OFF as usize,
            list.as_ptr() as u64,
        );
        put(&mut actions, record + ACTION_NAME_HASH_OFF as usize, hash);
        let mut pad = arena(PAD_BINDINGS + 4 * INPUTS + 16);
        put(&mut pad, PAD_ACTIONS, actions.as_ptr() as u64);
        put(&mut pad, PAD_SCHEME, 2u8);
        put(&mut pad, PAD_BINDINGS + 4 * id, 3u16);
        put(&mut pad, PAD_BINDINGS + 4 * id + 2, 2u8);
        let mut table = arena(4 * (id + 1));
        put(&mut table, 4 * id, 0x5b9f_d4e2u32);
        Control {
            pad,
            table,
            _actions: actions,
            _list: list,
            _mappings: mappings,
        }
    }

    fn live_of(c: &Control, id: usize) -> Option<bool> {
        // SAFETY: the test's own buffers, laid out as the title's.
        unsafe { input_live_at(c.pad.as_ptr() as usize, c.table.as_ptr() as usize, id) }
    }

    #[test]
    fn an_input_is_live_while_one_of_its_mappings_is() {
        let id = 0x0a5;
        assert_eq!(live_of(&control(id, 0x5b9f_d4e2, &[0, 1]), id), Some(true));
        assert_eq!(live_of(&control(id, 0x5b9f_d4e2, &[0, 0]), id), Some(false));
        assert_eq!(
            live_of(&control(id, 0x5b9f_d4e2, &[]), id),
            Some(false),
            "no mapping: not read"
        );
        // A record that is not the input's, no binding, or bound in another scheme: unknown.
        assert_eq!(live_of(&control(id, 0x1234_5678, &[1]), id), None);
        assert_eq!(live_of(&control(id, 0x5b9f_d4e2, &[1]), 0x0a6), None);
        let mut other = control(id, 0x5b9f_d4e2, &[1]);
        put(&mut other.pad, PAD_BINDINGS + 4 * id + 2, 1u8);
        assert_eq!(live_of(&other, id), None);
    }

    #[test]
    fn a_seat_runs_its_controls_while_one_of_its_inputs_is_live() {
        assert_eq!(any_live([None, Some(false), Some(true)]), Some(true));
        assert_eq!(any_live([None, Some(false), Some(false)]), Some(false));
        assert_eq!(any_live([None, None]), None, "nothing read: unknown");
        assert_eq!(any_live(std::iter::empty()), None);
    }

    /// The hospital wheelchair's own inputs (its push, its handbrake) and the
    /// guns on foot or as a passenger are no seat's: a seat that reads only them
    /// is driven with the on-foot keys.
    #[test]
    fn the_wheelchairs_and_a_passengers_inputs_are_no_seats_own() {
        for seat in [Seat::Driver, Seat::AircraftPilot] {
            for id in [0x12e, 0x12f, 0x0ba, 0x0bb, 0x033, 0x034] {
                assert!(!seat_inputs(seat).contains(&id), "{seat:?} {id:#x}");
            }
        }
        assert!(seat_inputs(Seat::Passenger).is_empty());
        assert!(seat_inputs(Seat::None).is_empty());
    }

    #[test]
    fn a_seat_gives_way_to_the_on_foot_keys_the_moment_its_controls_stop() {
        assert_eq!(keys_seat_of(Seat::Driver, Some(true)), Seat::Driver);
        assert_eq!(keys_seat_of(Seat::Driver, Some(false)), Seat::None);
        assert_eq!(keys_seat_of(Seat::AircraftPilot, Some(false)), Seat::None);
        // Unread: the seat's keys, as before.
        assert_eq!(keys_seat_of(Seat::Driver, None), Seat::Driver);
        assert_eq!(keys_seat_of(Seat::None, None), Seat::None);
    }

    /// Keyboard driving follows the menu at once, and only on the supported build.
    #[test]
    fn keyboard_driving_follows_the_setting_live() {
        let was = (
            BUILD_OK.load(Ordering::Relaxed),
            KEYBOARD_DRIVING.load(Ordering::Relaxed),
        );
        BUILD_OK.store(false, Ordering::Release);
        set_keyboard_driving(true);
        assert!(!keyboard_driving());
        BUILD_OK.store(true, Ordering::Release);
        assert!(keyboard_driving());
        set_keyboard_driving(false);
        assert!(!keyboard_driving());
        BUILD_OK.store(was.0, Ordering::Release);
        KEYBOARD_DRIVING.store(was.1, Ordering::Relaxed);
    }

    #[test]
    fn helicopter_model_uses_aircraft_controls() {
        // is_aircraft clears the vehicle pointer's low four flag bits.
        #[repr(align(16))]
        struct Vehicle([u8; 0x30]);

        let mut vehicle = Vehicle([0; 0x30]);
        let mut model = [0u32; 0x80];
        model[0x99 / 4] = u32::from_ne_bytes([0, MODEL_TYPE_VEHICLE, 0, 0]);
        write_u64(&mut vehicle.0, 0x20, model.as_ptr() as u64);
        for (vehicle_type, aircraft) in [(0, false), (1, true), (5, true), (6, true), (9, false)] {
            model[VEH_MODEL_TYPE_OFF as usize / 4] = vehicle_type;
            // SAFETY: vehicle and model cover the offsets read by is_aircraft.
            assert_eq!(unsafe { is_aircraft(vehicle.0.as_ptr() as u64) }, aircraft);
        }
    }

    #[test]
    fn auto_center_mode_delays_for_1_5s_and_cycles() {
        assert!(!should_bypass_auto_center_at(AutoCenterMode::On, 100, 200));
        assert!(should_bypass_auto_center_at(AutoCenterMode::Off, 0, 10_000_000));
        // Auto mode: no mouse motion yet -> allow centering.
        assert!(!should_bypass_auto_center_at(AutoCenterMode::Auto, 0, 500_000));
        // Within 1.5 s of mouse motion -> hold camera free.
        assert!(should_bypass_auto_center_at(
            AutoCenterMode::Auto,
            1_000_000,
            2_499_999
        ));
        // At/after 1.5 s idle -> smoothly auto-center.
        assert!(!should_bypass_auto_center_at(
            AutoCenterMode::Auto,
            1_000_000,
            2_500_000
        ));
        AUTO_CENTER_MODE.store(AutoCenterMode::On as u8, Ordering::SeqCst);
        assert_eq!(cycle_auto_center(), AutoCenterMode::Auto);
        assert_eq!(cycle_auto_center(), AutoCenterMode::Off);
        assert_eq!(cycle_auto_center(), AutoCenterMode::On);
    }

    #[test]
    fn cinematic_camera_active_matches_dominant_director_pointer() {
        let mut arena = vec![0u8; CAM_GAMEPLAY_DIRECTOR + 16];
        let base = arena.as_ptr() as usize;
        let mut cin_a = vec![0u64; 0x60];
        let mut cin_b = vec![0u64; 0x60];
        let gameplay = vec![0u64; 0x60];
        let other = vec![0u64; 0x60];
        let set_rs = |dir: &mut Vec<u64>, val: u32| {
            // SAFETY: `dir` holds 0x60 u64s (0x300 bytes), covering `+0x258`.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(dir.as_mut_ptr().cast::<u8>(), dir.len() * 8)
            };
            write_u32(bytes, CAM_DIR_RENDER_STATE_OFF as usize, val);
        };
        set_rs(&mut cin_a, 3);
        set_rs(&mut cin_b, 3);
        let cin_a_ptr = cin_a.as_ptr() as u64;
        let cin_b_ptr = cin_b.as_ptr() as u64;
        let game_ptr = gameplay.as_ptr() as u64;
        let other_ptr = other.as_ptr() as u64;
        unsafe {
            assert!(!cinematic_camera_active_in(base).0);
            write_u64(&mut arena, CAM_GAMEPLAY_DIRECTOR, game_ptr);
            write_u64(&mut arena, CAM_CINEMATIC_DIRECTOR, cin_a_ptr);
            write_u64(&mut arena, CAM_CINEMATIC_ALT_DIRECTOR, cin_b_ptr);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, game_ptr);
            assert!(!cinematic_camera_active_in(base).0);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, cin_a_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1470"));
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, cin_b_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1478"));
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, game_ptr);
            set_rs(&mut cin_b, 1);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1478"));
            set_rs(&mut cin_b, 3);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, other_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "non_gameplay"));
            write_u64(&mut arena, CAM_GAMEPLAY_DIRECTOR, 0);
            write_u64(&mut arena, CAM_CINEMATIC_DIRECTOR, 0x100);
            write_u64(&mut arena, CAM_CINEMATIC_ALT_DIRECTOR, 0x100);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, 0x100);
            assert!(!cinematic_camera_active_in(base).0);
        }
    }

    #[test]
    fn equipped_weapon_hash_detects_unarmed_and_pistol() {
        let mut arena = vec![0u8; PED_COMP_POOLS + 16];
        let mut player = vec![0u8; 0x100];
        player[0x30] = ENTITY_TYPE_PED;
        let ped_idx = 1usize;
        let ped_handle = 0x0046_0000 | ped_idx as u32;
        write_u32(&mut player, 0x9c, ped_handle);

        let stride = PED_COMP_WEAPON + 2;
        let mut comp_map = vec![0xffffu16; (ped_idx + 1) * stride];
        comp_map[ped_idx * stride + PED_COMP_WEAPON] = 0;

        let elem_size = 0x1930usize;
        let mut comp_pool = vec![0u8; elem_size];
        write_u32(&mut comp_pool, PED_WEAPON_HASH_OFF as usize, WEAPON_UNARMED_HASH);

        let mut pools = vec![0u64; stride * 2];
        pools[PED_COMP_WEAPON * 2] = comp_pool.as_ptr() as u64;
        pools[PED_COMP_WEAPON * 2 + 1] = elem_size as u64;

        write_u64(&mut arena, LOCAL_PLAYER, player.as_ptr() as u64);
        write_u32(&mut arena, PED_COMP_STRIDE, stride as u32);
        write_u64(&mut arena, PED_COMP_MAP, comp_map.as_ptr() as u64);
        write_u64(&mut arena, PED_COMP_POOLS, pools.as_ptr() as u64);

        let base = arena.as_ptr() as usize;
        // SAFETY: `arena` covers all `.data` globals read by `equipped_weapon_hash_in`.
        unsafe {
            assert_eq!(equipped_weapon_hash_in(base), Some(WEAPON_UNARMED_HASH));
            write_u32(&mut comp_pool, PED_WEAPON_HASH_OFF as usize, 0xd5dc_4865);
            assert_eq!(equipped_weapon_hash_in(base), Some(0xd5dc_4865));
        }
    }
}
