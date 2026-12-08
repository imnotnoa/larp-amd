//! Key cap prompts that follow the driver seat, live. Ported from Jaxe (`jaxe_hle::iconswap`).
//!
//! The title loads its prompts' icon movie once, on foot, before the player drives
//! (`larp_game::prompts::hook` serves it redrawn with the on-foot keys). But one title function picks an icon by
//! number each time it makes an icon's instance, in one of two ways (Series 1.0.2.1):
//! - a class of the icon movie by name: `sprintf(buf, "platform_xbsx.input_icons.Main_Button_%d", n)` at
//!   0x142A52F7D, then the instance from that name (a few icons, seen on foot: 5, 31, 32, 38);
//! - an `InputIconV2` instance (the title's icon class), handed the number by the call at 0x142A53064: the world's
//!   prompts (a pump's A, a vehicle's buttons).
//!
//! In a land or water vehicle's driver seat several keys act otherwise (Darner's mouse and keyboard: W and S are
//! the triggers, left Shift and Ctrl the left stick's up and down, the mouse buttons the bumpers): there the number
//! is swapped, on both ways, for the icon whose on-foot key cap shows the driver seat's key, as worked out from the
//! bindings ([`swaps`]). An icon whose driver-seat key no icon shows keeps its own.
//!
//! The map and the menus count as on foot (`crate::mousehook::vehicle_seat` is `None` there).
//! Every icon number asked for is logged once per context and way, with what it was shown as.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use larp_loader::callhook::{self, Regs};

use crate::mousehook::VehicleSeat;

/// The call of the title's string formatting for an icon's class name, and its target (offsets from the image's
/// base, Series 1.0.2.1).
const SITE: usize = 0x2a5_2f7d;
const TARGET: usize = 0x0bb_7840;
/// `mov r8d, r13d` right before it: the icon number as the format's argument.
const BEFORE_SITE: [u8; 3] = [0x45, 0x89, 0xE8];
/// The prompts in the world take the other way of the same function: an `InputIconV2` instance, no class name
/// formatted, and the icon number handed to it by the call at 0x142A53064 (to 0x142A530E0), as the second field of
/// the record `rdx` points to (`[rsp+58h]`, the number at `[rsp+60h]`; read there as `mov eax,[rbx+8]`).
const V2_SITE: usize = 0x2a5_3064;
const V2_TARGET: usize = 0x2a5_30e0;
/// `lea rdx, [rsp+58h]` and `mov r8, r12` right before it.
const BEFORE_V2_SITE: [u8; 8] = [0x48, 0x8D, 0x54, 0x24, 0x58, 0x4D, 0x89, 0xE0];

/// Places the swap. `false` (and nothing changed) when the bytes are not this build's.
///
/// # Safety
/// `base` is the mapped, bound image of the title, and no title thread runs yet.
pub unsafe fn install(base: usize) -> bool {
    if swaps().is_empty() {
        tracing::info!("prompts: icon swap not placed: the driver seat's key caps are the on-foot ones");
        return false;
    }
    // SAFETY: the caller's mapped image.
    let before = unsafe {
        std::slice::from_raw_parts((base + SITE - BEFORE_SITE.len()) as *const u8, BEFORE_SITE.len())
    };
    if before != BEFORE_SITE {
        tracing::warn!(found = ?before, "prompts: icon swap not placed: the code before 0x142a52f7d differs (another build?)");
        return false;
    }
    // SAFETY: the caller's mapped image.
    let before_v2 = unsafe {
        std::slice::from_raw_parts((base + V2_SITE - BEFORE_V2_SITE.len()) as *const u8, BEFORE_V2_SITE.len())
    };
    if before_v2 == BEFORE_V2_SITE {
        // SAFETY: the caller's promise; `redirect_call` checks the call's target.
        match unsafe { callhook::redirect_call(base + V2_SITE, base + V2_TARGET, icon_given) } {
            Ok(()) => tracing::info!("prompts: icon swap placed for the world's prompts (InputIconV2)"),
            Err(e) => tracing::warn!(error = %e, "prompts: icon swap for the world's prompts not placed"),
        }
    } else {
        tracing::warn!(found = ?before_v2, "prompts: icon swap for the world's prompts not placed: the code before 0x142a53064 differs");
    }
    // SAFETY: the caller's promise; `redirect_call` checks the call's target.
    match unsafe { callhook::redirect_call(base + SITE, base + TARGET, icon_named) } {
        Ok(()) => {
            tracing::info!("prompts: icon swap placed (driver-seat keys shown live)");
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "prompts: icon swap not placed");
            false
        }
    }
}

/// Where the player is, for the icons.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Context {
    OnFoot,
    Driving,
}

fn context() -> Context {
    if crate::mousehook::vehicle_seat() == VehicleSeat::Driver {
        Context::Driving
    } else {
        Context::OnFoot
    }
}

/// For each icon whose driver-seat key cap differs from its on-foot one, the icon whose on-foot key cap is the
/// driver seat's. Worked out once, from the bindings the prompts were drawn with.
fn swaps() -> &'static HashMap<u32, u32> {
    static SWAPS: OnceLock<HashMap<u32, u32>> = OnceLock::new();
    SWAPS.get_or_init(|| {
        let foot = larp_game::prompts::icon_labels(false);
        let driving = larp_game::prompts::icon_labels(true);
        let mut swaps = HashMap::new();
        let mut unmatched = Vec::new();
        for (number, label) in &driving {
            let Some((_, on_foot)) = foot.iter().find(|(n, _)| n == number) else {
                continue;
            };
            if on_foot == label {
                continue;
            }
            match foot.iter().find(|(_, shown)| shown == label) {
                Some(&(other, _)) => {
                    swaps.insert(*number, other);
                }
                None => unmatched.push(format!("{number} {on_foot:?} -> {label:?}")),
            }
        }
        let mut listed: Vec<_> = swaps.iter().map(|(a, b)| format!("{a}->{b}")).collect();
        listed.sort();
        tracing::info!(
            swaps = listed.join(" "),
            no_icon_with_the_driving_key = unmatched.join("; "),
            "prompts: icon swaps for the driver seat"
        );
        swaps
    })
}

/// The icon to show for `asked` where the player is now; logged once per icon, context and way.
fn swapped(asked: u32, way: &'static str) -> u32 {
    let context = context();
    let shown = match context {
        Context::Driving => swaps().get(&asked).copied().unwrap_or(asked),
        Context::OnFoot => asked,
    };
    static SEEN: Mutex<Option<HashSet<(u32, Context, &'static str)>>> = Mutex::new(None);
    let first = SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert((asked, context, way));
    if first {
        tracing::info!(asked, shown, context = ?context, way, "prompts: icon asked for (first time in this context)");
    }
    shown
}

/// Before the title formats an icon's class name: its number in `r8`, swapped while driving.
unsafe extern "C" fn icon_named(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers, restored after this returns.
    let regs = unsafe { &mut *regs };
    let asked = regs.r8 as u32;
    let shown = swapped(asked, "class name");
    if shown != asked {
        regs.r8 = (regs.r8 & !0xFFFF_FFFF) | u64::from(shown);
    }
}

/// Before the title hands an `InputIconV2` its icon: the number at `rdx + 8` (the caller's own stack record),
/// swapped while driving.
unsafe extern "C" fn icon_given(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers; `rdx` is `lea rdx, [rsp+58h]` of the caller (checked at placing).
    let regs = unsafe { &mut *regs };
    if regs.rdx == 0 {
        return;
    }
    let number = (regs.rdx as usize + 8) as *mut u32;
    // SAFETY: the caller's stack record, live for the call.
    let asked = unsafe { number.read_unaligned() };
    let shown = swapped(asked, "InputIconV2");
    if shown != asked {
        // SAFETY: as above; the caller wrote it for this call only.
        unsafe { number.write_unaligned(shown) };
    }
}
