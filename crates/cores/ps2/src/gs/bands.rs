//! Scoped CPU raster jobs. Each job owns the same scanlines in all writable
//! surfaces. Sprites can omit Z when they only read it. Band order is free,
//! but the caller must preserve primitive order within each band.
pub(super) struct Band<'a> {
    pub y: usize,
    pub color: &'a mut [[u8; 4]],
    pub rgb: &'a mut [[u8; 3]],
    pub depth: &'a mut [[u8; 4]],
}

pub(super) fn render(
    target: Band<'_>,
    stride: usize,
    width: usize,
    draw: impl Fn(Band<'_>) -> bool + Sync,
) -> bool {
    const HEIGHT: usize = 8;
    const WORKERS: usize = 4;
    let Band {
        y,
        color,
        rgb,
        depth,
    } = target;
    let mut jobs: [Vec<_>; WORKERS] = std::array::from_fn(|_| Vec::new());
    let mut zs = depth.chunks_mut(stride * HEIGHT);
    for (i, (color, rgb)) in color
        .chunks_mut(stride * HEIGHT)
        .zip(rgb.chunks_mut(width * HEIGHT))
        .enumerate()
    {
        jobs[i % WORKERS].push(Band {
            y: y + i * HEIGHT,
            color,
            rgb,
            depth: zs.next().unwrap_or_default(),
        });
    }
    let render = |job: &mut Vec<Band<'_>>| {
        let mut dirty = false;
        for band in job.drain(..) {
            dirty |= draw(band);
        }
        dirty
    };
    let (local, helpers) = jobs.split_first_mut().unwrap();
    let mut dirty = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for job in helpers.iter_mut().filter(|j| !j.is_empty()) {
            if let Ok(h) = std::thread::Builder::new().spawn_scoped(scope, || render(job)) {
                handles.push(h);
            }
        }
        let mut dirty = render(local);
        for h in handles {
            dirty |= h.join().unwrap();
        }
        dirty
    });
    // If a thread could not be started, its bands are still pending.
    for job in helpers {
        dirty |= render(job);
    }
    dirty
}
