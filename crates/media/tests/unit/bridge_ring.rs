//! @author kongweiguang

use super::*;
use windows::Win32::Graphics::{
    Direct3D::D3D_DRIVER_TYPE_WARP,
    Direct3D11::{D3D11_SDK_VERSION, D3D11CreateDevice},
};

/// A software device can also verify real COM textures do not alias and format invalidation,
/// without a dual GPU environment.
#[test]
fn bridge_rotates_and_invalidates_ring() {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            Default::default(),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
    }
    let device = device.unwrap();
    let mut bridge = CrossAdapterTextureBridge::new();
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ..Default::default()
    };
    let textures: Vec<_> = (0..5)
        .map(|_| bridge.ensure_encoder_texture(&device, &desc).unwrap())
        .collect();
    for (index, texture) in textures[..4].iter().enumerate() {
        assert!(!textures[..index].contains(texture));
    }
    assert_eq!(textures[0], textures[4]);
    desc.Width *= 2;
    let resized = bridge.ensure_encoder_texture(&device, &desc).unwrap();
    assert!(!textures.contains(&resized));
    assert_eq!(bridge.textures.allocated_slot_count(), 1);
    desc.Format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    assert_ne!(
        bridge.ensure_encoder_texture(&device, &desc).unwrap(),
        resized
    );
    assert_eq!(bridge.textures.allocated_slot_count(), 1);
}
