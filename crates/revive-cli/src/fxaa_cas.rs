//! Native-resolution GPU filtering. Reuse both intermediates until the
//! source changes size. Repainting the UI reuses the last filtered frame.
pub(super) struct FxaaCas {
    pipelines: [wgpu::ComputePipeline; 2],
    sampler: wgpu::Sampler,
    groups: Option<[wgpu::BindGroup; 2]>,
}

impl FxaaCas {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("PS2 FXAA + CAS"),
            source: wgpu::ShaderSource::Wgsl(include_str!("fxaa_cas.wgsl").into()),
        });
        let pipelines = ["fxaa", "cas"].map(|entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: None,
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipelines,
            sampler,
            groups: None,
        }
    }

    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
    ) -> wgpu::TextureView {
        let mut input = source.create_view(&Default::default());
        self.groups = Some(std::array::from_fn(|i| {
            let output = device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("PS2 filter output"),
                    size: source.size(),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::STORAGE_BINDING,
                    view_formats: &[],
                })
                .create_view(&Default::default());
            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&output),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ];
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("PS2 filter"),
                layout: &self.pipelines[i].get_bind_group_layout(0),
                entries: if i == 0 { &entries } else { &entries[..2] },
            });
            input = output;
            group
        }));
        input
    }

    pub(super) fn run(&self, device: &wgpu::Device, queue: &wgpu::Queue, width: u32, height: u32) {
        let mut encoder = device.create_command_encoder(&Default::default());
        for (pipeline, group) in self.pipelines.iter().zip(self.groups.as_ref().unwrap()) {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
        }
        queue.submit([encoder.finish()]);
    }
}
