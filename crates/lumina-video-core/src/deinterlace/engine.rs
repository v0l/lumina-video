use std::borrow::Cow;
use std::time::Instant;

use crate::deinterlace::policy::Pass;
use wgpu::util::DeviceExt;

const OUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const CHROMA_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg8Unorm;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tuning {
    #[default]
    Normal,
    Weave,
    SpatialOnly,
}

pub struct FieldJob<'a> {
    pub cur: &'a [wgpu::Texture; 3],
    pub prev: Option<&'a [wgpu::Texture; 3]>,
    pub next: Option<&'a [wgpu::Texture; 3]>,
    pub width: u32,
    pub height: u32,
    pub planar: bool,
    pub bottom_first: bool,
    pub second_field: bool,
    pub pass: Pass,
    pub full_range: bool,
    pub bt601: bool,
    pub tuning: Tuning,
}

struct Target {
    width: u32,
    height: u32,
    _chroma: wgpu::Texture,
    chroma_view: wgpu::TextureView,
    out: wgpu::Texture,
    out_view: wgpu::TextureView,
}

pub struct Deinterlacer {
    chroma_pipeline: wgpu::RenderPipeline,
    luma_pipeline: wgpu::RenderPipeline,
    blit_pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    blit_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    dummy_chroma: wgpu::TextureView,
    target: Option<Target>,
}

fn texture_entry(binding: u32, filterable: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn uniform_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    size: u64,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: std::num::NonZeroU64::new(size),
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

fn pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    fragment: &str,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(fragment),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn bytes_of(words: &[u32; 12], floats: [f32; 4]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, w) in words.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    for (i, f) in floats.iter().enumerate() {
        out[48 + i * 4..48 + i * 4 + 4].copy_from_slice(&f.to_ne_bytes());
    }
    out
}

impl Deinterlacer {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Deinterlacer {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("deinterlace"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("deinterlace.wgsl"))),
        });
        let blit_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("deinterlace_blit"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!("deinterlace_blit.wgsl"))),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("deinterlace_layout"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::FRAGMENT, 64),
                texture_entry(1, false),
                texture_entry(2, false),
                texture_entry(3, false),
                texture_entry(4, false),
                texture_entry(5, false),
                texture_entry(6, false),
                texture_entry(7, false),
                texture_entry(8, false),
                texture_entry(9, false),
                sampler_entry(10),
                texture_entry(11, true),
            ],
        });
        let blit_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("deinterlace_blit_layout"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::VERTEX, 16),
                texture_entry(1, true),
                sampler_entry(2),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("deinterlace_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let blit_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("deinterlace_blit_pipeline_layout"),
            bind_group_layouts: &[Some(&blit_layout)],
            immediate_size: 0,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("deinterlace_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("deinterlace_params"),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dummy = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("deinterlace_dummy"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CHROMA_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        Deinterlacer {
            chroma_pipeline: pipeline(
                device,
                &pipeline_layout,
                &module,
                "fs_chroma",
                CHROMA_FORMAT,
            ),
            luma_pipeline: pipeline(device, &pipeline_layout, &module, "fs_luma", OUT_FORMAT),
            blit_pipeline: pipeline(
                device,
                &blit_pipeline_layout,
                &blit_module,
                "fs_main",
                target_format,
            ),
            layout,
            blit_layout,
            sampler,
            params,
            dummy_chroma: dummy.create_view(&wgpu::TextureViewDescriptor::default()),
            target: None,
        }
    }

    fn target_for(&mut self, device: &wgpu::Device, width: u32, height: u32) -> &Target {
        let stale = self
            .target
            .as_ref()
            .is_none_or(|t| t.width != width || t.height != height);
        if stale {
            let make = |w: u32, h: u32, format| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("deinterlace_target"),
                    size: wgpu::Extent3d {
                        width: w.max(1),
                        height: h.max(1),
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            };
            let chroma = make(width.div_ceil(2), height.div_ceil(2), CHROMA_FORMAT);
            let out = make(width, height, OUT_FORMAT);
            self.target = Some(Target {
                width,
                height,
                chroma_view: chroma.create_view(&wgpu::TextureViewDescriptor::default()),
                _chroma: chroma,
                out_view: out.create_view(&wgpu::TextureViewDescriptor::default()),
                out,
            });
        }
        self.target.as_ref().unwrap()
    }

    pub fn output(&self) -> Option<&wgpu::Texture> {
        self.target.as_ref().map(|t| &t.out)
    }

    pub fn size(&self) -> Option<(u32, u32)> {
        self.target.as_ref().map(|t| (t.width, t.height))
    }

    pub fn run(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, job: &FieldJob) {
        let (w, h) = (job.width.max(1), job.height.max(1));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let first_parity = u32::from(job.bottom_first);
        let kept = if job.second_field {
            1 - first_parity
        } else {
            first_parity
        };
        let (method, temporal, scale) = match (job.pass, job.tuning) {
            (Pass::Bob, Tuning::Weave) => (0, 0, 1.0),
            (Pass::Bob, _) => (1u32, 0u32, 1.0f32),
            (Pass::Adaptive, Tuning::SpatialOnly) => (2, 0, 1.0),
            (Pass::Adaptive, Tuning::Weave) => (0, 0, 1.0),
            (Pass::Adaptive, Tuning::Normal) => (2, 1, 1.0),
        };
        let words = [
            w,
            h,
            cw,
            ch,
            kept,
            method,
            u32::from(job.planar),
            temporal,
            u32::from(job.second_field),
            0,
            0,
            0,
        ];
        queue.write_buffer(
            &self.params,
            0,
            &bytes_of(
                &words,
                [
                    f32::from(u8::from(job.bt601)),
                    f32::from(u8::from(job.full_range)),
                    scale,
                    0.0,
                ],
            ),
        );
        self.target_for(device, w, h);
        let target = self.target.as_ref().unwrap();
        let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
        let prev = job.prev.unwrap_or(job.cur);
        let next = job.next.unwrap_or(job.cur);
        let frames = [job.cur, prev, next];
        let views: Vec<wgpu::TextureView> =
            frames.iter().flat_map(|f| f.iter().map(view)).collect();
        let bind = |chroma_done: &wgpu::TextureView| {
            let mut entries = vec![wgpu::BindGroupEntry {
                binding: 0,
                resource: self.params.as_entire_binding(),
            }];
            for (i, v) in views.iter().enumerate() {
                entries.push(wgpu::BindGroupEntry {
                    binding: 1 + i as u32,
                    resource: wgpu::BindingResource::TextureView(v),
                });
            }
            entries.push(wgpu::BindGroupEntry {
                binding: 10,
                resource: wgpu::BindingResource::Sampler(&self.sampler),
            });
            entries.push(wgpu::BindGroupEntry {
                binding: 11,
                resource: wgpu::BindingResource::TextureView(chroma_done),
            });
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("deinterlace_bind"),
                layout: &self.layout,
                entries: &entries,
            })
        };
        let chroma_bind = bind(&self.dummy_chroma);
        let luma_bind = bind(&target.chroma_view);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("deinterlace"),
        });
        let draw = |encoder: &mut wgpu::CommandEncoder,
                    pipeline: &wgpu::RenderPipeline,
                    bind: &wgpu::BindGroup,
                    view: &wgpu::TextureView| {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("deinterlace_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        };
        draw(
            &mut encoder,
            &self.chroma_pipeline,
            &chroma_bind,
            &target.chroma_view,
        );
        draw(
            &mut encoder,
            &self.luma_pipeline,
            &luma_bind,
            &target.out_view,
        );
        queue.submit(Some(encoder.finish()));
    }

    pub fn run_timed(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, job: &FieldJob) -> f32 {
        let started = Instant::now();
        self.run(device, queue, job);
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        started.elapsed().as_secs_f32() * 1000.0
    }

    pub fn draw(&self, device: &wgpu::Device, pass: &mut wgpu::RenderPass<'_>, crop: [f32; 4]) {
        let Some(target) = self.target.as_ref() else {
            return;
        };
        let mut bytes = [0u8; 16];
        for (i, f) in crop.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&f.to_ne_bytes());
        }
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("deinterlace_crop"),
            contents: &bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("deinterlace_blit_bind"),
            layout: &self.blit_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&target.out_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        pass.set_pipeline(&self.blit_pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..6, 0..1);
    }
}
