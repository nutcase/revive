use super::*;

// Real texture sampling/readback catches channel order and format-only changes.
#[test]
#[ignore = "requires a GPU adapter; run explicitly with --ignored"]
fn gpu_upload_preserves_rgb_rgba_bgra_colors_and_format_changes() {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .unwrap();
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut renderer = WgpuGameRenderer::new(&device, target_format, RgbFilter::Nearest);
    let expected: Vec<u8> = (0..514)
        .flat_map(|i| [i as u8, (i * 37) as u8, (i * 13 + 10) as u8, 255])
        .collect();
    let rgb: Vec<_> = expected
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| p[..3].iter().copied())
        .collect();
    let bgra: Vec<_> = expected
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0], p[3]])
        .collect();
    for (format, bytes, fixed_aspect) in [
        (PixelFormat::Bgra8888, &bgra[..], false),
        (PixelFormat::Rgba8888, &expected[..], false),
        (PixelFormat::Rgb24, &rgb[..], false),
        (PixelFormat::Bgra8888, &bgra[..], false),
        (PixelFormat::Rgba8888, &expected[..], true),
    ] {
        if fixed_aspect {
            renderer.set_display_aspect((4, 3));
        }
        renderer.upload_frame(&device, &queue, bytes, 257, 2, format);
        let mapped = read_pixels(&device, &queue, &mut renderer, 257, 2);
        for y in 0..2 {
            let actual = &mapped[y * 257 * 4..(y + 1) * 257 * 4];
            if fixed_aspect {
                // A 4:3 display in a 257x2 target occupies only the center.
                // Uploading a non-square source must not stretch it back out.
                assert_eq!(&actual[..4], &[0, 0, 0, 255]);
                assert_eq!(&actual[256 * 4..], &[0, 0, 0, 255]);
                assert_ne!(&actual[128 * 4..128 * 4 + 3], &[0, 0, 0]);
                continue;
            }
            let expected = &expected[y * 257 * 4..(y + 1) * 257 * 4];
            for (i, (&a, &b)) in actual.iter().zip(expected).enumerate() {
                assert!(
                    a.abs_diff(b) <= 1,
                    "{format:?} row={y} byte={i}: {a} != {b}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a GPU adapter; run explicitly with --ignored"]
fn gpu_cubic_rgb_interpolates_channels_and_clamps_edges() {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .unwrap();
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut renderer = WgpuGameRenderer::new(&device, target_format, RgbFilter::Cubic);
    let corners = [255, 0, 30, 0, 255, 70, 255, 0, 90, 0, 255, 130];
    renderer.upload_frame(&device, &queue, &corners, 2, 2, PixelFormat::Rgb24);
    let pixels = read_pixels(&device, &queue, &mut renderer, 3, 3);
    for (i, color) in [
        (0, [255, 0, 30, 255]),
        (2, [0, 255, 70, 255]),
        (4, [128, 128, 80, 255]),
        (6, [255, 0, 90, 255]),
        (8, [0, 255, 130, 255]),
    ] {
        for (&a, b) in pixels[i * 4..][..4].iter().zip(color) {
            assert!(a.abs_diff(b) <= 1, "pixel {i}: {a} != {b}");
        }
    }
    // Switching between sRGB color and the cubic RGB source at a
    // constant size must select the right view, pipeline and row pitch.
    let rgba = [64, 32, 192, 255].repeat(4);
    renderer.upload_frame(&device, &queue, &rgba, 2, 2, PixelFormat::Rgba8888);
    let other = read_pixels(&device, &queue, &mut renderer, 2, 2);
    assert!(other.iter().zip(rgba).all(|(&a, b)| a.abs_diff(b) <= 1));
    renderer.upload_frame(&device, &queue, &corners, 2, 2, PixelFormat::Rgb24);
    assert_eq!(read_pixels(&device, &queue, &mut renderer, 3, 3), pixels);

    // A one-texel white stroke at 3x scale. The inner taps at a third
    // of a texel from its center retain 7/9 of the peak intensity.
    let mut line = [0; 5 * 3];
    line[6..9].fill(255);
    renderer.upload_frame(&device, &queue, &line, 5, 1, PixelFormat::Rgb24);
    let enlarged = read_pixels(&device, &queue, &mut renderer, 15, 3);
    for (x, expected) in [
        (0, 0),
        (5, 85),
        (6, 198),
        (7, 255),
        (8, 198),
        (9, 85),
        (14, 0),
    ] {
        let at = (15 + x) * 4;
        for c in &enlarged[at..at + 3] {
            assert!(c.abs_diff(expected) <= 1, "stroke x={x}: {c} != {expected}");
        }
    }
}

fn read_pixels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &mut WgpuGameRenderer,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let pitch = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("color_test_target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: target_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("color_test_readback"),
        size: u64::from(pitch * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("color_test_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        renderer.draw(queue, &mut pass, width, height, 0);
    }
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback.map_async(wgpu::MapMode::Read, .., move |result| {
        tx.send(result).unwrap();
    });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(10)),
        })
        .unwrap();
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap()
        .unwrap();

    let mapped = readback.get_mapped_range(..);
    mapped
        .chunks_exact(pitch as usize)
        .flat_map(|row| row[..width as usize * 4].iter().copied())
        .collect()
}

#[test]
#[ignore = "manual GPU release benchmark"]
fn benchmark_rgb_upload_and_render() {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .unwrap();
    eprintln!("GPU: {:?}", adapter.get_info());
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    for (src_w, src_h, width, height) in [
        (320, 240, 320, 240),
        (320, 240, 1280, 960),
        (1024, 894, 960, 720),
        (1024, 894, 1920, 1440),
    ] {
        let rgb: Vec<u8> = (0..src_w * src_h * 3).map(|i| (i * 37) as u8).collect();
        let mut rgba = vec![0u8; src_w * src_h * 4];
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rgb_benchmark"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        for (packed, filter) in [
            (false, RgbFilter::Nearest),
            (true, RgbFilter::Nearest),
            (true, RgbFilter::Cubic),
        ] {
            let mut renderer =
                WgpuGameRenderer::new(&device, wgpu::TextureFormat::Rgba8UnormSrgb, filter);
            let mut upload_time = Duration::ZERO;
            let mut total_time = Duration::ZERO;
            for frame in 0..120 {
                let start = Instant::now();
                if packed {
                    renderer.upload_frame(
                        &device,
                        &queue,
                        black_box(&rgb),
                        src_w,
                        src_h,
                        PixelFormat::Rgb24,
                    );
                } else {
                    for (src, dst) in black_box(&rgb)
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .zip(rgba.as_chunks_mut::<4>().0)
                    {
                        dst[..3].copy_from_slice(src);
                        dst[3] = 255;
                    }
                    renderer.upload_frame(
                        &device,
                        &queue,
                        &rgba,
                        src_w,
                        src_h,
                        PixelFormat::Rgba8888,
                    );
                }
                let uploaded = start.elapsed();
                let mut encoder = device.create_command_encoder(&Default::default());
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                    renderer.draw(&queue, &mut pass, width, height, 0);
                }
                queue.submit([encoder.finish()]);
                device
                    .poll(wgpu::PollType::Wait {
                        submission_index: None,
                        timeout: Some(Duration::from_secs(10)),
                    })
                    .unwrap();
                if frame >= 20 {
                    upload_time += uploaded;
                    total_time += start.elapsed();
                }
            }
            eprintln!("RGB source={src_w}x{src_h} target={width}x{height} packed={packed} filter={filter:?}: upload={:?}/frame synchronized_total={:?}/frame", upload_time/100, total_time/100);
        }
    }
}

#[test]
#[ignore = "requires a GPU adapter; run explicitly with --ignored"]
fn gpu_fxaa_cas_preserves_flat_colors_and_smooths_diagonals() {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut renderer = WgpuGameRenderer::new(
        &device,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RgbFilter::FxaaCas,
    );
    for (w, h) in [(1, 1), (23, 17)] {
        let color = [27, 96, 219];
        renderer.upload_frame(
            &device,
            &queue,
            &color.repeat(w * h),
            w,
            h,
            PixelFormat::Rgb24,
        );
        let pixels = read_pixels(&device, &queue, &mut renderer, w as u32, h as u32);
        for pixel in pixels.chunks_exact(4) {
            assert!(pixel
                .iter()
                .zip([27, 96, 219, 255])
                .all(|(&a, b)| a.abs_diff(b) <= 1));
        }
    }
    let data: Vec<u8> = (0..17)
        .flat_map(|y| (0..23).flat_map(move |x| [if x > 2 * y { 255 } else { 0 }; 3]))
        .collect();
    renderer.upload_frame(&device, &queue, &data, 23, 17, PixelFormat::Rgb24);
    let pixels = read_pixels(&device, &queue, &mut renderer, 23, 17);
    assert!(pixels.chunks_exact(4).any(|p| (5..250).contains(&p[0])));
    assert_eq!(&pixels[22 * 4..23 * 4], &[255; 4]);
    assert_eq!(&pixels[16 * 23 * 4..][..4], &[0, 0, 0, 255]);
}
