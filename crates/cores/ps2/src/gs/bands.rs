//! Scoped CPU raster jobs. Each job owns the same scanlines in all writable
//! surfaces. Sprites can omit Z when they only read it. Band order is free,
//! but the caller must preserve primitive order within each band.
pub(super) const HEIGHT: usize = 8;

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
    use crate::parallel::LANES as WORKERS;
    let Band {
        y,
        color,
        rgb,
        depth,
    } = target;
    let count = rgb.len().div_ceil(width * HEIGHT);
    let mut jobs: [(Vec<_>, bool); WORKERS] = std::array::from_fn(|i| {
        (
            Vec::with_capacity(count.saturating_sub(i).div_ceil(WORKERS)),
            false,
        )
    });
    let mut zs = depth.chunks_mut(stride * HEIGHT);
    for (i, (color, rgb)) in color
        .chunks_mut(stride * HEIGHT)
        .zip(rgb.chunks_mut(width * HEIGHT))
        .enumerate()
    {
        jobs[i % WORKERS].0.push(Band {
            y: y + i * HEIGHT,
            color,
            rgb,
            depth: zs.next().unwrap_or_default(),
        });
    }
    let n = jobs.iter().take_while(|(job, _)| !job.is_empty()).count();
    crate::parallel::run(&mut jobs[..n], |(job, changed)| {
        for band in job.drain(..) {
            *changed |= draw(band);
        }
    });
    jobs.iter().any(|(_, changed)| *changed)
}
