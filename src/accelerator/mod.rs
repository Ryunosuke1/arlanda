pub mod wgpu_backend;

use bytemuck::{Pod, Zeroable};

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct GpuPool {
    pub pool_type: u32,      // 0: UniswapV2, 1: Curve, etc.
    pub token0_idx: u32,
    pub token1_idx: u32,
    pub fee_ppm: u32,
    pub reserve0: f32,       // Using f32 for GPU compatibility
    pub reserve1: f32,
    pub extra_param: f32,    // Reserved for Curve-specific or V3 parameters
    pub padding: u32,        // Align to 16 bytes
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct GpuPrice {
    pub price: f32,
}
