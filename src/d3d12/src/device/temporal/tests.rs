use core::{cell::Cell, ffi::c_void, ptr, sync::atomic::AtomicBool};
use std::sync::{Arc, Mutex};

use dxmt_core::presenter::framegen::TemporalScaler;
use dxmt_util::{
    com::ComObject,
    dxgi_consts::{
        DXGI_FORMAT_R8_TYPELESS, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16_TYPELESS,
        DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32_UINT,
        DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_UNKNOWN,
    },
    private_data::PrivateData,
};
use winemetal_sys::Obj;
use winemetal_wire::{
    WMT_PIXEL_FORMAT_DEPTH32_FLOAT, WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8,
    WMT_PIXEL_FORMAT_INVALID, WMT_PIXEL_FORMAT_R8_UNORM, WMT_PIXEL_FORMAT_RGBA8_UNORM,
    WMTFXTemporalScalerInfo, WMTTextureInfo,
};

use super::{
    DXGI_FORMAT_R16G16_TYPELESS, DXGI_FORMAT_R32G32_TYPELESS, Scratch, TEMPORAL_SCALER_VTBL,
    TemporalScalerObject, colour_pixel_format, create_temporal_denoised_scaler, denoised_info_eq,
    optional_colour_pixel_format, preferred_depth_pixel_format, supports_temporal_denoised_scaler,
    typed_dxgi_format, zeroed_denoised_desc, zeroed_denoised_info,
};
use crate::{
    abi::ext::D3D12ScalerDesc,
    com::{DXGI_ERROR_UNSUPPORTED, E_INVALIDARG, release_com},
    device::Device,
};

#[test]
fn supports_and_create_validate_null_and_unsupported() {
    // SAFETY: null companion pointer returns 0.
    let supported = unsafe { supports_temporal_denoised_scaler(ptr::null_mut()) };
    assert_eq!(supported, 0);

    let dev = Box::into_raw(Device::new_dummy());
    // SAFETY: `Device::EXT_OFFSET` is within `Device`.
    let ext_this = unsafe { dev.cast::<c_void>().byte_add(Device::EXT_OFFSET) };

    // SAFETY: dummy device has `mtl = None` -> 0.
    assert_eq!(unsafe { supports_temporal_denoised_scaler(ext_this) }, 0);

    let mut out: *mut c_void = ptr::without_provenance_mut(0xdead);
    let desc = zeroed_denoised_desc();
    // SAFETY: null `desc` returns `E_INVALIDARG`.
    let hr = unsafe { create_temporal_denoised_scaler(ext_this, ptr::null(), &raw mut out) };
    assert_eq!(hr, E_INVALIDARG);
    // SAFETY: null `out` returns `E_INVALIDARG`.
    let hr = unsafe { create_temporal_denoised_scaler(ext_this, &raw const desc, ptr::null_mut()) };
    assert_eq!(hr, E_INVALIDARG);

    // SAFETY: unsupported dummy device zeroes `out` and returns `DXGI_ERROR_UNSUPPORTED`.
    let hr = unsafe { create_temporal_denoised_scaler(ext_this, &raw const desc, &raw mut out) };
    assert_eq!(hr, DXGI_ERROR_UNSUPPORTED);
    assert!(out.is_null());

    // SAFETY: releases initial reference on `dev`.
    assert_eq!(unsafe { release_com(dev) }, 0);
}

#[test]
fn optional_colour_format_and_info_eq_behave_as_expected() {
    assert_eq!(
        optional_colour_pixel_format(0, DXGI_FORMAT_UNKNOWN),
        Some((0, WMT_PIXEL_FORMAT_INVALID))
    );
    assert_eq!(
        optional_colour_pixel_format(0, DXGI_FORMAT_R16G16B16A16_FLOAT),
        Some((0, WMT_PIXEL_FORMAT_INVALID))
    );
    assert_eq!(optional_colour_pixel_format(1, DXGI_FORMAT_UNKNOWN), None);
    assert_eq!(optional_colour_pixel_format(1, DXGI_FORMAT_R32_UINT), None);
    let parsed = optional_colour_pixel_format(1, DXGI_FORMAT_R16G16B16A16_FLOAT);
    assert!(matches!(parsed, Some((1, fmt)) if fmt != WMT_PIXEL_FORMAT_INVALID));

    let a = zeroed_denoised_info();
    let mut b = zeroed_denoised_info();
    assert!(denoised_info_eq(&a, &b));
    b.transparency_overlay_enabled = 1;
    assert!(!denoised_info_eq(&a, &b));
}

#[test]
fn typed_dxgi_format_resolves_scalar_and_two_channel_typeless() {
    assert_eq!(
        typed_dxgi_format(DXGI_FORMAT_R8_TYPELESS),
        DXGI_FORMAT_R8_UNORM
    );
    assert_eq!(
        typed_dxgi_format(DXGI_FORMAT_R16_TYPELESS),
        DXGI_FORMAT_R16_UNORM
    );
    assert_eq!(
        typed_dxgi_format(DXGI_FORMAT_R32_TYPELESS),
        DXGI_FORMAT_R32_FLOAT
    );
    assert_eq!(
        typed_dxgi_format(DXGI_FORMAT_R16G16_TYPELESS),
        DXGI_FORMAT_R16G16_FLOAT
    );
    assert_eq!(
        typed_dxgi_format(DXGI_FORMAT_R32G32_TYPELESS),
        DXGI_FORMAT_R32G32_FLOAT
    );

    for fmt in [
        DXGI_FORMAT_R8_TYPELESS,
        DXGI_FORMAT_R16_TYPELESS,
        DXGI_FORMAT_R32_TYPELESS,
        DXGI_FORMAT_R16G16_TYPELESS,
        DXGI_FORMAT_R32G32_TYPELESS,
    ] {
        assert_ne!(
            colour_pixel_format(typed_dxgi_format(fmt)),
            WMT_PIXEL_FORMAT_INVALID
        );
    }
    assert!(matches!(
        optional_colour_pixel_format(1, DXGI_FORMAT_R8_TYPELESS),
        Some((1, fmt)) if fmt != WMT_PIXEL_FORMAT_INVALID
    ));
}

thread_local! {
    static NEW_TEXTURE_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[unsafe(export_name = "MTLDevice_newTemporalScaler")]
extern "C-unwind" fn fake_new_temporal_scaler(
    _dev: u64,
    _info: *const WMTFXTemporalScalerInfo,
) -> u64 {
    0xC001
}

#[unsafe(export_name = "MTLDevice_newFence")]
extern "C-unwind" fn fake_new_fence(_dev: u64) -> u64 {
    0xC002
}

#[unsafe(export_name = "MTLDevice_newTexture")]
extern "C-unwind" fn fake_new_texture(_dev: u64, _info: *mut WMTTextureInfo) -> u64 {
    let n = NEW_TEXTURE_CALLS.with(|c| {
        let cur = c.get();
        c.set(cur + 1);
        cur
    });
    0xC100 + (n as u64)
}

#[test]
fn reactive_scratch_is_cached_per_scaler() {
    NEW_TEXTURE_CALLS.with(|c| c.set(0));
    let mut dev = Device::new_dummy();
    // SAFETY: fake non-zero `MTLDevice` handle (`NSObject_release` is a no-op in tests).
    dev.mtl = unsafe { Obj::adopt(0x1001) };
    let dev_ptr = Box::into_raw(dev);

    let info = WMTFXTemporalScalerInfo {
        color_format: WMT_PIXEL_FORMAT_RGBA8_UNORM,
        output_format: WMT_PIXEL_FORMAT_RGBA8_UNORM,
        depth_format: WMT_PIXEL_FORMAT_INVALID,
        motion_format: WMT_PIXEL_FORMAT_INVALID,
        input_width: 1280,
        input_height: 720,
        output_width: 2560,
        output_height: 1440,
        input_content_min_scale: 1.0,
        input_content_max_scale: 4.0,
        auto_exposure: 0,
        input_content_properties_enabled: 1,
        requires_synchronous_initialization: 0,
        reactive_mask_enabled: 1,
        reactive_mask_format: WMT_PIXEL_FORMAT_R8_UNORM,
        output_resolution_motion_vectors: 0,
        jittered_motion_vectors: 0,
    };
    let desc = D3D12ScalerDesc {
        input_width: 1280,
        input_height: 720,
        output_width: 2560,
        output_height: 1440,
        color_format: DXGI_FORMAT_UNKNOWN,
        output_format: DXGI_FORMAT_UNKNOWN,
        depth_format: DXGI_FORMAT_UNKNOWN,
        motion_format: DXGI_FORMAT_UNKNOWN,
        reactive_mask_format: DXGI_FORMAT_R8_UNORM,
        input_content_min_scale: 1.0,
        input_content_max_scale: 4.0,
        auto_exposure: 0,
        output_resolution_motion_vectors: 0,
        jittered_motion_vectors: 0,
    };
    // SAFETY: `0x1001` is the test device handle handled by our fakes.
    let scaler = Arc::new(unsafe { TemporalScaler::new(0x1001, info) });
    let obj = TemporalScalerObject {
        vtbl: &TEMPORAL_SCALER_VTBL,
        com: ComObject::with_initial_ref(),
        private_data: PrivateData::default(),
        device: dev_ptr,
        desc,
        info,
        denoised: false,
        denoised_desc: zeroed_denoised_desc(),
        denoised_info: zeroed_denoised_info(),
        scaler,
        fresh: AtomicBool::new(true),
        depth_scratch: Mutex::new(None),
        motion_scratch: Mutex::new(None),
        output_scratch: Mutex::new(None),
        reactive_scratch: Mutex::new(None),
        denoised_scratches: Default::default(),
    };

    let first = obj
        .get_scratch(Scratch::Reactive)
        .expect("reactive scratch allocated");
    assert_eq!(NEW_TEXTURE_CALLS.with(Cell::get), 1);
    assert_eq!(first.info().pixel_format, WMT_PIXEL_FORMAT_R8_UNORM);
    assert_eq!(first.info().width, 1280);
    assert_eq!(first.info().height, 720);

    let second = obj
        .get_scratch(Scratch::Reactive)
        .expect("reactive scratch cached");
    assert_eq!(NEW_TEXTURE_CALLS.with(Cell::get), 1);
    assert!(Arc::ptr_eq(&first, &second));
}

#[test]
fn preferred_depth_format_tries_d32s8_first_with_d32_fallback() {
    const DXGI_FORMAT_R32G8X24_TYPELESS: u32 = 19;
    const DXGI_FORMAT_D32_FLOAT_S8X24_UINT: u32 = 20;
    let cases = [
        (
            DXGI_FORMAT_R32G8X24_TYPELESS,
            true,
            (
                WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8,
                Some(WMT_PIXEL_FORMAT_DEPTH32_FLOAT),
            ),
        ),
        (
            DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
            true,
            (
                WMT_PIXEL_FORMAT_DEPTH32_FLOAT_STENCIL8,
                Some(WMT_PIXEL_FORMAT_DEPTH32_FLOAT),
            ),
        ),
        (
            DXGI_FORMAT_R32G8X24_TYPELESS,
            false,
            (WMT_PIXEL_FORMAT_DEPTH32_FLOAT, None),
        ),
        (
            DXGI_FORMAT_R32_FLOAT,
            true,
            (
                winemetal_wire::WMT_PIXEL_FORMAT_R32_FLOAT,
                Some(WMT_PIXEL_FORMAT_DEPTH32_FLOAT),
            ),
        ),
        (
            DXGI_FORMAT_R32_FLOAT,
            false,
            (WMT_PIXEL_FORMAT_DEPTH32_FLOAT, None),
        ),
        (
            DXGI_FORMAT_R32_TYPELESS,
            true,
            (WMT_PIXEL_FORMAT_DEPTH32_FLOAT, None),
        ),
        (
            DXGI_FORMAT_R32_TYPELESS,
            false,
            (WMT_PIXEL_FORMAT_DEPTH32_FLOAT, None),
        ),
    ];
    for (fmt, view_as_srv, expected) in cases {
        assert_eq!(preferred_depth_pixel_format(fmt, view_as_srv), expected);
    }
}
