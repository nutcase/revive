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
    let mut zs = depth.chunks_mut(stride * HEIGHT);
    let bands = color
        .chunks_mut(stride * HEIGHT)
        .zip(rgb.chunks_mut(width * HEIGHT))
        .enumerate()
        .map(|(i, (color, rgb))| Band {
            y: y + i * HEIGHT,
            color,
            rgb,
            depth: zs.next().unwrap_or_default(),
        });
    // Claim rows on demand. Each worker owns all writes to its band and
    // replays the original draw order without holding the queue lock.
    let queue = std::sync::Mutex::new(bands);
    let mut jobs = [false; WORKERS];
    crate::parallel::run(&mut jobs[..count.min(WORKERS)], |changed| {
        loop {
            let band = queue.lock().unwrap().next();
            let Some(band) = band else { break };
            *changed |= draw(band);
        }
    });
    jobs.into_iter().any(|changed| changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uneven_bands_cover_each_row_once_with_independent_pitches() {
        const WIDTH: usize = 5;
        const STRIDE: usize = 8;
        const ROWS: usize = HEIGHT * 9 + 3;
        let mut color = vec![[0; 4]; STRIDE * ROWS];
        let mut rgb = vec![[0; 3]; WIDTH * ROWS];
        let mut depth = vec![[0; 4]; STRIDE * ROWS];
        let target = Band {
            y: 7,
            color: &mut color,
            rgb: &mut rgb,
            depth: &mut depth,
        };
        assert!(render(target, STRIDE, WIDTH, |band| {
            for (i, ((row, line), z)) in band
                .color
                .chunks_mut(STRIDE)
                .zip(band.rgb.chunks_mut(WIDTH))
                .zip(band.depth.chunks_mut(STRIDE))
                .enumerate()
            {
                row[0][0] += 1;
                line[0][1] = (band.y + i) as u8;
                z[0][2] = (band.y + i) as u8;
            }
            band.y + band.rgb.len() / WIDTH == 7 + ROWS
        }));
        for y in 0..ROWS {
            assert_eq!(color[y * STRIDE][0], 1);
            assert_eq!(rgb[y * WIDTH][1], (7 + y) as u8);
            assert_eq!(depth[y * STRIDE][2], (7 + y) as u8);
        }
    }
}
