use std::sync::Arc;
use wgpu::util::DeviceExt;
use crate::accelerator::GpuPool;
use crate::errors::ArlandaError;

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    token_count: u32,
    pool_count: u32,
}

pub struct WgpuAccelerator {
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub pipeline: wgpu::ComputePipeline,
}

impl WgpuAccelerator {
    pub async fn new() -> Result<Self, ArlandaError> {
        let instance = wgpu::Instance::default();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
            .ok_or_else(|| ArlandaError::Internal("failed to find a GPU adapter".to_string()))?;

        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("Arlanda Accelerator"),
                    required_features: wgpu::Features::empty(),
                    required_limits: adapter.limits(),
                    memory_hints: wgpu::MemoryHints::default(),
                },
                None,
            )
            .await
            .map_err(|e| ArlandaError::Internal(format!("failed to create WGPU device: {}", e)))?;

        let shader_source = format!(
            "{}\n{}\n{}\n{}",
            include_str!("shaders/uniswap_v2.wgsl"),
            include_str!("shaders/uniswap_v3.wgsl"),
            include_str!("shaders/curve.wgsl"),
            include_str!("shaders/common.wgsl")
        );

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Solver Shader"),
            source: wgpu::ShaderSource::Wgsl(shader_source.into()),
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Residual Pipeline"),
            layout: None,
            module: &shader,
            entry_point: "compute_residuals",
            cache: None,
            compilation_options: Default::default(),
        });

        Ok(Self {
            device: Arc::new(device),
            queue: Arc::new(queue),
            pipeline,
        })
    }

    pub async fn compute_residuals(
        &self,
        pools: &[GpuPool],
        prices: &[f32],
        token_count: usize,
    ) -> Result<Vec<f32>, ArlandaError> {
        let res = self.batch_compute_residuals(pools, prices, token_count).await?;
        Ok(res[0].clone())
    }

    pub async fn batch_compute_residuals(
        &self,
        pools: &[GpuPool],
        flat_prices: &[f32],
        token_count: usize,
    ) -> Result<Vec<Vec<f32>>, ArlandaError> {
        let batch_size = flat_prices.len() / token_count;
        if batch_size == 0 {
            return Ok(vec![]);
        }

        let pools_buffer = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Pools Buffer"),
            contents: bytemuck::cast_slice(pools),
            usage: wgpu::BufferUsages::STORAGE,
        });

        let prices_buffer = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Prices Buffer"),
            contents: bytemuck::cast_slice(flat_prices),
            usage: wgpu::BufferUsages::STORAGE,
        });

        let residuals_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Residuals Buffer"),
            size: (batch_size * token_count * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let params = Params {
            token_count: token_count as u32,
            pool_count: pools.len() as u32,
        };
        let params_buffer = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Params Buffer"),
            contents: bytemuck::cast_slice(&[params]),
            usage: wgpu::BufferUsages::UNIFORM,
        });

        let bind_group_layout = self.pipeline.get_bind_group_layout(0);
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Residual Bind Group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: pools_buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: prices_buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: residuals_buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: params_buffer.as_entire_binding() },
            ],
        });

        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Compute Encoder"),
        });

        {
            let mut compute_pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Residual Pass"),
                timestamp_writes: None,
            });
            compute_pass.set_pipeline(&self.pipeline);
            compute_pass.set_bind_group(0, &bind_group, &[]);
            let workgroup_x = (pools.len() as u32).div_ceil(64);
            let workgroup_y = batch_size as u32;
            compute_pass.dispatch_workgroups(workgroup_x, workgroup_y, 1);
        }

        let staging_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Staging Buffer"),
            size: (batch_size * token_count * 4) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        encoder.copy_buffer_to_buffer(&residuals_buffer, 0, &staging_buffer, 0, (batch_size * token_count * 4) as u64);

        self.queue.submit(Some(encoder.finish()));

        let buffer_slice = staging_buffer.slice(..);
        let (sender, receiver) = futures::channel::oneshot::channel();
        buffer_slice.map_async(wgpu::MapMode::Read, move |v| sender.send(v).unwrap());

        self.device.poll(wgpu::Maintain::Wait);

        if let Ok(Ok(())) = receiver.await {
            let data = buffer_slice.get_mapped_range();
            let residuals_i32: &[i32] = bytemuck::cast_slice(&data);
            
            let mut results = Vec::with_capacity(batch_size);
            for b in 0..batch_size {
                let start = b * token_count;
                let end = start + token_count;
                let batch_residuals = &residuals_i32[start..end];
                let residuals_f32: Vec<f32> = batch_residuals.iter().map(|&v| v as f32 / 1000000.0).collect();
                results.push(residuals_f32);
            }

            drop(data);
            staging_buffer.unmap();
            Ok(results)
        } else {
            Err(ArlandaError::Internal("failed to read from GPU".to_string()))
        }
    }
}
