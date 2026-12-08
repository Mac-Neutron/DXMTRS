//! Per-class cached Objective-C `IMP` + `Sel` dispatch for command encoders.

#[cfg(target_arch = "aarch64")]
use core::cell::Cell;
#[cfg(target_arch = "aarch64")]
use std::{sync::Mutex, thread::LocalKey};

use objc2::runtime::AnyObject;
#[cfg(target_arch = "aarch64")]
use objc2::runtime::{AnyClass, Imp, Sel};

use crate::float_cast::u64_to_usize;

/// Reinterprets a guest handle as a raw `AnyObject` pointer without dereferencing it.
pub(super) const fn raw_obj(handle: u64) -> *mut AnyObject {
    core::ptr::with_exposed_provenance_mut(u64_to_usize(handle))
}

/// Per-class leaked table cache pairing Objective-C class pointers with optional `IMP` structs.
#[cfg(target_arch = "aarch64")]
pub(super) struct ClassImpCache<T: Sync + 'static> {
    entries: Mutex<Vec<(usize, Option<&'static T>)>>,
}

#[cfg(target_arch = "aarch64")]
impl<T: Sync + 'static> ClassImpCache<T> {
    /// Creates an empty per-class `IMP` cache.
    pub(super) const fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
        }
    }

    /// Returns the cached `IMP` table for `obj`'s Objective-C class, resolving it once per class.
    pub(super) fn get<O: ?Sized>(
        &self,
        tl: &'static LocalKey<Cell<(usize, Option<&'static T>)>>,
        obj: &O,
        resolve: impl FnOnce(&AnyClass) -> Option<T>,
    ) -> Option<&'static T> {
        // SAFETY: `obj` is a live Objective-C object/protocol proxy whose first word is `isa`.
        let any = unsafe { &*core::ptr::from_ref(obj).cast::<AnyObject>() };
        let cls = any.class();
        let cls_addr = core::ptr::from_ref(cls).addr();
        let cached = tl.with(Cell::get);
        if cached.0 == cls_addr {
            return cached.1;
        }
        let table = self.get_slow(cls, cls_addr, resolve);
        tl.with(|c| c.set((cls_addr, table)));
        table
    }

    #[cold]
    fn get_slow(
        &self,
        cls: &AnyClass,
        cls_addr: usize,
        resolve: impl FnOnce(&AnyClass) -> Option<T>,
    ) -> Option<&'static T> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(addr, table) in guard.iter() {
            if addr == cls_addr {
                return table;
            }
        }
        let table = resolve(cls).map(|t| -> &'static T { Box::leak(Box::new(t)) });
        guard.push((cls_addr, table));
        table
    }
}

/// Resolves `(sel, IMP)` for `cls` using `class_getInstanceMethod` and `method_getImplementation`.
///
/// Uses `instance_method` rather than `class_getMethodImplementation` so forwarding proxies such as
/// Xcode GPU Capture `CaptureMTL*` wrappers return `None` instead of `_objc_msgForward`.
///
/// # Safety
///
/// `F` must match the Objective-C ABI signature of `[cls sel]` and have the size of `Imp`.
#[cfg(target_arch = "aarch64")]
pub(super) unsafe fn resolve_method<F: Copy>(cls: &AnyClass, sel: Sel) -> Option<(Sel, F)> {
    let method = cls.instance_method(sel)?;
    let imp = method.implementation();
    if core::mem::size_of::<F>() != core::mem::size_of::<Imp>() {
        return None;
    }
    // SAFETY: `F` has `Imp`'s size and the caller guarantees `F` matches `[cls sel]`.
    let func = unsafe { core::mem::transmute_copy::<Imp, F>(&imp) };
    Some((sel, func))
}

#[cfg(target_arch = "aarch64")]
macro_rules! res_imp {
    ($cls:expr, $sel:literal) => {{
        // SAFETY: the inferred `Imp*` type matches the ARM64 Objective-C ABI of `$sel`.
        unsafe { crate::g3::imp::resolve_method($cls, objc2::runtime::Sel::register($sel)) }
    }};
}

#[cfg(target_arch = "aarch64")]
pub(super) use res_imp;
