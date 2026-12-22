#![cfg(target_os = "linux")]

use std::sync::Arc;

use lumina_video_core::deinterlace::engine::{Deinterlacer, FieldJob, Tuning};
use lumina_video_core::deinterlace::policy::Pass;

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn lavapipe_gpu() -> Option<Arc<Gpu>> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
        .into_iter()
        .find(|a| a.get_info().name.to_lowercase().contains("llvmpipe"))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
        ..Default::default()
    }))
    .ok()?;
    Some(Arc::new(Gpu { device, queue }))
}

#[derive(Clone)]
struct Planes {
    w: u32,
    h: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Planes {
    fn cw(&self) -> u32 {
        self.w.div_ceil(2)
    }
    fn ch(&self) -> u32 {
        self.h.div_ceil(2)
    }
}

const BG: u8 = 60;
const BAR: u8 = 180;
const BAR_WIDTH: i32 = 14;

type Scene = dyn Fn(i32, i32, i32) -> (u8, u8, u8);

fn bar(x0: i32, slope_num: i32, per_field: i32) -> impl Fn(i32, i32, i32) -> (u8, u8, u8) {
    move |x, y, t| {
        let edge = x0 + per_field * t + (y * slope_num) / 2;
        if x >= edge && x < edge + BAR_WIDTH {
            (BAR, 128, 128)
        } else {
            (BG, 128, 128)
        }
    }
}

fn progressive(scene: &Scene, w: u32, h: u32, t: i32) -> Planes {
    let mut p = Planes {
        w,
        h,
        y: vec![0; (w * h) as usize],
        u: vec![0; (w.div_ceil(2) * h.div_ceil(2)) as usize],
        v: vec![0; (w.div_ceil(2) * h.div_ceil(2)) as usize],
    };
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            p.y[(y as u32 * w + x as u32) as usize] = scene(x, y, t).0;
        }
    }
    let cw = p.cw() as i32;
    for cy in 0..p.ch() as i32 {
        for cx in 0..cw {
            let (_, u, v) = scene((cx * 2).min(w as i32 - 1), (cy * 2).min(h as i32 - 1), t);
            p.u[(cy * cw + cx) as usize] = u;
            p.v[(cy * cw + cx) as usize] = v;
        }
    }
    p
}

fn interlaced(scene: &Scene, w: u32, h: u32, frame: i32, top_first: bool) -> Planes {
    let first = progressive(scene, w, h, 2 * frame);
    let second = progressive(scene, w, h, 2 * frame + 1);
    let (even, odd) = if top_first {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let mut out = first.clone();
    for y in 0..h as usize {
        let src = if y % 2 == 0 { even } else { odd };
        let row = y * w as usize;
        out.y[row..row + w as usize].copy_from_slice(&src.y[row..row + w as usize]);
    }
    let cw = out.cw() as usize;
    for cy in 0..out.ch() as usize {
        let src = if cy % 2 == 0 { even } else { odd };
        let row = cy * cw;
        out.u[row..row + cw].copy_from_slice(&src.u[row..row + cw]);
        out.v[row..row + cw].copy_from_slice(&src.v[row..row + cw]);
    }
    out
}

fn static_frame(w: u32, h: u32, f: impl Fn(i32, i32) -> (u8, u8, u8) + 'static) -> Planes {
    let scene = move |x, y, _t| f(x, y);
    progressive(&scene, w, h, 0)
}

struct Rig {
    gpu: Arc<Gpu>,
    di: Deinterlacer,
}

struct Upload {
    textures: [wgpu::Texture; 3],
}

impl Rig {
    fn new() -> Option<Rig> {
        let gpu = lavapipe_gpu()?;
        let di = Deinterlacer::new(&gpu.device, wgpu::TextureFormat::Rgba8Unorm);
        Some(Rig { gpu, di })
    }

    fn texture(
        &self,
        w: u32,
        h: u32,
        format: wgpu::TextureFormat,
        bytes: &[u8],
        bpp: u32,
    ) -> wgpu::Texture {
        let t = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test_plane"),
            size: wgpu::Extent3d {
                width: w.max(1),
                height: h.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * bpp),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        t
    }

    fn upload(&self, p: &Planes, planar: bool) -> Upload {
        let y = self.texture(p.w, p.h, wgpu::TextureFormat::R8Unorm, &p.y, 1);
        if planar {
            let u = self.texture(p.cw(), p.ch(), wgpu::TextureFormat::R8Unorm, &p.u, 1);
            let v = self.texture(p.cw(), p.ch(), wgpu::TextureFormat::R8Unorm, &p.v, 1);
            return Upload {
                textures: [y, u, v],
            };
        }
        let mut uv = Vec::with_capacity(p.u.len() * 2);
        for (a, b) in p.u.iter().zip(&p.v) {
            uv.push(*a);
            uv.push(*b);
        }
        let uv = self.texture(p.cw(), p.ch(), wgpu::TextureFormat::Rg8Unorm, &uv, 2);
        let dummy = self.texture(1, 1, wgpu::TextureFormat::R8Unorm, &[0], 1);
        Upload {
            textures: [y, uv, dummy],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn field(
        &mut self,
        prev: &Upload,
        cur: &Upload,
        next: &Upload,
        size: (u32, u32),
        planar: bool,
        bottom_first: bool,
        second_field: bool,
        pass: Pass,
        tuning: Tuning,
    ) -> Vec<u8> {
        let job = FieldJob {
            cur: &cur.textures,
            prev: Some(&prev.textures),
            next: Some(&next.textures),
            width: size.0,
            height: size.1,
            planar,
            bottom_first,
            second_field,
            pass,
            full_range: false,
            bt601: false,
            tuning,
        };
        self.di.run(&self.gpu.device, &self.gpu.queue, &job);
        self.read()
    }

    fn read(&self) -> Vec<u8> {
        let out = self.di.output().expect("output texture");
        let (w, h) = self.di.size().unwrap();
        let bpr = (w * 4).div_ceil(256) * 256;
        let buf = self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (bpr * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: out,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.gpu.queue.submit(Some(enc.finish()));
        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.gpu
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range().unwrap();
        let mut rgb = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(data[(y * bpr + x * 4) as usize]);
            }
        }
        drop(data);
        buf.unmap();
        rgb
    }

    fn reference(&mut self, truth: &Planes, planar: bool) -> Vec<u8> {
        let up = self.upload(truth, planar);
        self.field(
            &up,
            &up,
            &up,
            (truth.w, truth.h),
            planar,
            false,
            false,
            Pass::Bob,
            Tuning::Weave,
        )
    }
}

struct Run {
    out: Vec<u8>,
    reference: Vec<u8>,
}

fn comb_energy(img: &[u8], w: u32, h: u32) -> u64 {
    let mut sum = 0u64;
    for y in 1..h as usize - 1 {
        for x in 0..w as usize {
            let c = img[y * w as usize + x] as i32;
            let a = img[(y - 1) * w as usize + x] as i32;
            let b = img[(y + 1) * w as usize + x] as i32;
            sum += (2 * c - a - b).unsigned_abs() as u64;
        }
    }
    sum
}

fn wrong_pixels(a: &[u8], b: &[u8], tolerance: i32) -> usize {
    a.iter()
        .zip(b)
        .filter(|(x, y)| (**x as i32 - **y as i32).abs() > tolerance)
        .count()
}

fn max_error(a: &[u8], b: &[u8]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (*x as i32 - *y as i32).abs())
        .max()
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn moving(
    rig: &mut Rig,
    scene: &Scene,
    size: (u32, u32),
    frame: i32,
    second: bool,
    top_first: bool,
    planar: bool,
    pass: Pass,
    tuning: Tuning,
    invert_order: bool,
) -> Run {
    let (w, h) = size;
    let prev = rig.upload(&interlaced(scene, w, h, frame - 1, top_first), planar);
    let cur = rig.upload(&interlaced(scene, w, h, frame, top_first), planar);
    let next = rig.upload(&interlaced(scene, w, h, frame + 1, top_first), planar);
    let told_bottom_first = if invert_order { top_first } else { !top_first };
    let out = rig.field(
        &prev,
        &cur,
        &next,
        size,
        planar,
        told_bottom_first,
        second,
        pass,
        tuning,
    );
    let t = 2 * frame + i32::from(second);
    let reference = rig.reference(&progressive(scene, w, h, t), planar);
    Run { out, reference }
}

const SIZE: (u32, u32) = (96, 64);

#[test]
fn a_bar_moving_4_px_per_field_has_no_combing_after_deinterlacing() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 0, 4);
    let (w, h) = SIZE;
    let woven = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Bob,
        Tuning::Weave,
        false,
    );
    let bob = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Bob,
        Tuning::Normal,
        false,
    );
    let adaptive = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Normal,
        false,
    );
    let contrast = (BAR as i32 - BG as i32) as f64 * 1.164;
    let edges = 2u64;
    let shifted_rows = (h as u64 - 2) / 2;
    let derived_pixels = shifted_rows * edges * 4;
    let weave_wrong = wrong_pixels(&woven.out, &woven.reference, 8) as u64;
    let weave_comb = comb_energy(&woven.out, w, h);
    let bob_comb = comb_energy(&bob.out, w, h);
    let adaptive_comb = comb_energy(&adaptive.out, w, h);
    let reference_comb = comb_energy(&adaptive.reference, w, h);
    eprintln!(
        "moving bar comb energy: weave {weave_comb}, bob {bob_comb}, adaptive {adaptive_comb}, progressive truth {reference_comb}; derived wrong pixels for weave {derived_pixels}, measured {weave_wrong}; contrast {contrast:.0} levels"
    );
    assert!(
        weave_wrong.abs_diff(derived_pixels) <= edges * 4 * 2,
        "the woven frame must be wrong on 4 px per edge on every other row"
    );
    assert!(weave_comb > 2 * (derived_pixels as f64 * contrast * 0.9) as u64);
    for (name, run, comb) in [
        ("bob", &bob, bob_comb),
        ("adaptive", &adaptive, adaptive_comb),
    ] {
        assert_eq!(
            wrong_pixels(&run.out, &run.reference, 2),
            0,
            "{name} differs from the progressive truth"
        );
        assert!(
            comb <= reference_comb + (w as u64) * 2,
            "{name} comb {comb} against truth {reference_comb}"
        );
        assert!(
            comb * 50 < weave_comb,
            "{name} must remove the combing, weave {weave_comb}"
        );
    }
}

#[test]
fn both_fields_of_a_frame_land_on_their_own_instant() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 0, 4);
    for second in [false, true] {
        let run = moving(
            &mut rig,
            &scene,
            SIZE,
            2,
            second,
            true,
            false,
            Pass::Adaptive,
            Tuning::Normal,
            false,
        );
        assert_eq!(
            wrong_pixels(&run.out, &run.reference, 2),
            0,
            "second_field {second}"
        );
    }
}

#[test]
fn a_diagonal_edge_moving_through_the_fields_loses_almost_all_combing() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(10, 1, 4);
    let woven = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Bob,
        Tuning::Weave,
        false,
    );
    let adaptive = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Normal,
        false,
    );
    let rows = SIZE.1 as usize;
    let edges = 2usize;
    let bad_woven = wrong_pixels(&woven.out, &woven.reference, 8);
    let bad_adaptive = wrong_pixels(&adaptive.out, &adaptive.reference, 8);
    eprintln!(
        "diagonal edge: weave wrong pixels {bad_woven}, adaptive wrong pixels {bad_adaptive}, rows {rows}"
    );
    assert!(bad_woven >= rows / 2 * edges * 3);
    assert!(
        bad_adaptive <= (rows / 2) * edges * 2,
        "a half pixel interpolation error can touch at most 2 px per edge on interpolated rows"
    );
    assert!(bad_adaptive * 2 < bad_woven);
}

#[test]
fn a_static_test_card_is_unchanged_to_within_one_level() {
    let Some(mut rig) = Rig::new() else { return };
    let (w, h) = (96u32, 64u32);
    let card = static_frame(w, h, |x, y| {
        let line = y % 8 == 3;
        let grid = x % 16 == 5;
        let checker = ((x / 4) + (y / 2)) % 2 == 0 && x > 60;
        let y_level = if line || grid {
            235
        } else if checker {
            200
        } else {
            50 + (x as u32 * 2) as u8 % 90
        };
        (y_level, 100 + (x % 40) as u8, 140 + (y % 30) as u8)
    });
    let up = rig.upload(&card, false);
    let reference = rig.reference(&card, false);
    for planar in [false, true] {
        let up = if planar {
            rig.upload(&card, true)
        } else {
            Upload {
                textures: up.textures.clone(),
            }
        };
        for second in [false, true] {
            for bottom_first in [false, true] {
                let out = rig.field(
                    &up,
                    &up,
                    &up,
                    (w, h),
                    planar,
                    bottom_first,
                    second,
                    Pass::Adaptive,
                    Tuning::Normal,
                );
                let worst = max_error(&out, &reference);
                assert!(
                    worst <= 1,
                    "static card changed by {worst} levels (planar {planar}, second {second}, bff {bottom_first})"
                );
            }
        }
    }
}

#[test]
fn red_proof_without_the_temporal_check_static_detail_is_softened() {
    let Some(mut rig) = Rig::new() else { return };
    let (w, h) = (96u32, 64u32);
    let card = static_frame(w, h, |_x, y| (if y % 4 == 1 { 235 } else { 40 }, 128, 128));
    let up = rig.upload(&card, false);
    let reference = rig.reference(&card, false);
    let with_check = rig.field(
        &up,
        &up,
        &up,
        (w, h),
        false,
        false,
        false,
        Pass::Adaptive,
        Tuning::Normal,
    );
    let spatial_only = rig.field(
        &up,
        &up,
        &up,
        (w, h),
        false,
        false,
        false,
        Pass::Adaptive,
        Tuning::SpatialOnly,
    );
    let kept = max_error(&with_check, &reference);
    let softened = max_error(&spatial_only, &reference);
    eprintln!("static one pixel lines: with temporal check max error {kept}, without {softened}");
    assert!(kept <= 1);
    assert!(
        softened > 60,
        "the red proof must fail the static test, got {softened}"
    );
}

#[test]
fn red_proof_without_any_deinterlacing_the_moving_bar_combs() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 0, 4);
    let woven = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Weave,
        false,
    );
    let wrong = wrong_pixels(&woven.out, &woven.reference, 2);
    assert!(
        wrong > 100,
        "weave must fail the moving bar test, wrong pixels {wrong}"
    );
}

#[test]
fn top_first_and_bottom_first_give_the_same_picture_for_the_same_instant() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 1, 4);
    for second in [false, true] {
        let tff = moving(
            &mut rig,
            &scene,
            SIZE,
            3,
            second,
            true,
            false,
            Pass::Adaptive,
            Tuning::Normal,
            false,
        );
        let bff = moving(
            &mut rig,
            &scene,
            SIZE,
            3,
            second,
            false,
            false,
            Pass::Adaptive,
            Tuning::Normal,
            false,
        );
        assert_eq!(tff.reference, bff.reference);
        let diff = max_error(&tff.out, &bff.out);
        let wrong_tff = wrong_pixels(&tff.out, &tff.reference, 40);
        let wrong_bff = wrong_pixels(&bff.out, &bff.reference, 40);
        eprintln!(
            "order: tff vs bff max difference {diff}, wrong against truth tff {wrong_tff} bff {wrong_bff}"
        );
        let derived_bound = SIZE.1 as usize / 2 * 2;
        assert!(wrong_tff <= derived_bound && wrong_bff <= derived_bound);
        assert_eq!(wrong_tff, wrong_bff);
    }
}

#[test]
fn red_proof_with_the_field_order_inverted_the_order_test_fails() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 0, 4);
    let right = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Normal,
        false,
    );
    let inverted = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Normal,
        true,
    );
    let ok = wrong_pixels(&right.out, &right.reference, 2);
    let bad = wrong_pixels(&inverted.out, &inverted.reference, 2);
    eprintln!("field order: correct wrong pixels {ok}, inverted {bad}");
    assert_eq!(ok, 0);
    assert!(
        bad > 100,
        "inverting the field order must fail the order test, got {bad}"
    );
}

#[test]
fn planar_420_and_nv12_agree() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = |x: i32, y: i32, t: i32| {
        let edge = 12 + 4 * t;
        if x >= edge && x < edge + 14 {
            (BAR, 90 + (y % 20) as u8, 170)
        } else {
            (BG, 128, 100)
        }
    };
    let nv = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        false,
        Pass::Adaptive,
        Tuning::Normal,
        false,
    );
    let pl = moving(
        &mut rig,
        &scene,
        SIZE,
        3,
        false,
        true,
        true,
        Pass::Adaptive,
        Tuning::Normal,
        false,
    );
    assert_eq!(nv.out, pl.out);
}

#[test]
fn odd_sizes_and_420_chroma_are_handled_and_the_output_is_the_input_size() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(5, 0, 3);
    let sizes = [
        (1u32, 1u32),
        (2, 1),
        (1, 2),
        (3, 3),
        (17, 9),
        (33, 47),
        (64, 31),
        (47, 64),
        (5, 40),
    ];
    for (w, h) in sizes {
        for planar in [false, true] {
            for pass in [Pass::Bob, Pass::Adaptive] {
                for second in [false, true] {
                    let run = moving(
                        &mut rig,
                        &scene,
                        (w, h),
                        2,
                        second,
                        true,
                        planar,
                        pass,
                        Tuning::Normal,
                        false,
                    );
                    assert_eq!(run.out.len(), (w * h) as usize, "{w}x{h}");
                    assert_eq!(rig.di.size(), Some((w, h)));
                }
            }
        }
    }
}

#[test]
fn nothing_is_read_outside_the_textures_a_flat_picture_stays_flat_at_every_size() {
    let Some(mut rig) = Rig::new() else { return };
    let mut seed = 0x2545F491u32;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut sizes = vec![(1u32, 1u32), (1, 7), (7, 1), (2, 2), (3, 1)];
    for _ in 0..16 {
        sizes.push((1 + next() % 40, 1 + next() % 40));
    }
    let scope = rig
        .gpu
        .device
        .push_error_scope(wgpu::ErrorFilter::Validation);
    for (w, h) in sizes {
        let flat = static_frame(w, h, |_, _| (150, 100, 160));
        let reference_planes = rig.reference(&flat, false);
        let first = reference_planes[0];
        assert!(reference_planes.iter().all(|p| *p == first));
        for planar in [false, true] {
            let up = rig.upload(&flat, planar);
            for pass in [Pass::Bob, Pass::Adaptive] {
                for second in [false, true] {
                    for bottom_first in [false, true] {
                        let out = rig.field(
                            &up,
                            &up,
                            &up,
                            (w, h),
                            planar,
                            bottom_first,
                            second,
                            pass,
                            Tuning::Normal,
                        );
                        assert_eq!(out.len(), (w * h) as usize);
                        let worst = max_error(&out, &reference_planes);
                        assert!(
                            worst <= 1,
                            "{w}x{h} {pass:?} planar {planar}: a read outside the texture shows as {worst} levels off a flat picture"
                        );
                    }
                }
            }
        }
    }
    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "wgpu validation error: {error:?}");
}

#[test]
fn a_missing_neighbour_frame_falls_back_to_the_current_one_without_error() {
    let Some(mut rig) = Rig::new() else { return };
    let scene = bar(20, 0, 4);
    let (w, h) = SIZE;
    let cur = rig.upload(&interlaced(&scene, w, h, 0, true), false);
    let job = FieldJob {
        cur: &cur.textures,
        prev: None,
        next: None,
        width: w,
        height: h,
        planar: false,
        bottom_first: false,
        second_field: false,
        pass: Pass::Adaptive,
        full_range: false,
        bt601: false,
        tuning: Tuning::Normal,
    };
    rig.di.run(&rig.gpu.device, &rig.gpu.queue, &job);
    let out = rig.read();
    assert_eq!(out.len(), (w * h) as usize);
}
