// SPDX-License-Identifier: GPL-3.0-only
// Injected into Horizon's CPU LOD module. Read existing immutable samples only.
use horizon_client::lod::{SpanOffsets, Surface, TileColumns, TileSurface, TileWater16};
use std::{collections::BTreeMap, sync::Arc};

pub const TILE_CELLS: usize = 16 * 16;

fn tile_len(tile: &TileColumns) -> usize {
    match &tile.offsets {
        SpanOffsets::Empty(len) => *len,
        SpanOffsets::U16(offsets) => offsets.len().saturating_sub(1),
        SpanOffsets::U32(offsets) => offsets.len().saturating_sub(1),
    }
}

fn present(mask: &[u64; 4], cell: usize) -> bool {
    mask[cell / 64] & (1 << (cell % 64)) != 0
}

pub fn surface(tile: &TileColumns, cell: usize) -> Option<Surface> {
    if cell >= TILE_CELLS {
        return None;
    }
    match &tile.surface {
        TileSurface::None => None,
        TileSurface::I16(s) if present(&s.present, cell) => {
            let water = match &s.water {
                TileWater16::Uniform {
                    present: mask,
                    heights,
                    state,
                } if present(mask, cell) => Some((i32::from(heights[cell]), *state)),
                TileWater16::Mixed {
                    present: mask,
                    heights,
                    states,
                } if present(mask, cell) => Some((i32::from(heights[cell]), states[cell])),
                _ => None,
            };
            Some(Surface {
                height: i32::from(s.heights[cell]),
                state: s.states[cell],
                water,
                biome: s.biomes[cell],
            })
        }
        TileSurface::I32(s) if present(&s.present, cell) => Some(Surface {
            height: s.heights[cell],
            state: s.states[cell],
            water: s
                .water
                .as_ref()
                .filter(|_| present(&s.water_present, cell))
                .map(|w| (w.heights[cell], w.states[cell])),
            biome: s.biomes[cell],
        }),
        _ => None,
    }
}

pub fn priority(
    x: i32,
    z: i32,
    level: u8,
    focus: [f64; 2],
    span: [f64; 2],
) -> (bool, std::cmp::Reverse<u8>, u64, i32, i32) {
    let size = (16_i64 << level.min(22)) as f64;
    let dx = (focus[0] - (f64::from(x) + 0.5) * size).abs() - size / 2.;
    let dz = (focus[1] - (f64::from(z) + 0.5) * size).abs() - size / 2.;
    (
        dx > span[0] / 2. || dz > span[1] / 2.,
        std::cmp::Reverse(level),
        (dx.max(0.).powi(2) + dz.max(0.).powi(2)) as u64,
        x,
        z,
    )
}

pub fn snapshots(
    lod: &horizon_client::lod::Lod,
    known: &BTreeMap<(i32, i32, u8), usize>,
    focus: [f64; 2],
    span: [f64; 2],
    limit: usize,
) -> Vec<(horizon_client::lod::TileKey, Arc<TileColumns>)> {
    let limit = limit.min(8);
    if limit == 0 {
        return Vec::new();
    }
    let mut available: Vec<_> = lod
        .ready
        .iter()
        .filter(|(key, columns)| {
            known.get(&(key.x, key.z, key.level)).copied() != Some(Arc::as_ptr(columns) as usize)
        })
        .filter(|(_, columns)| {
            tile_len(columns) == TILE_CELLS && !matches!(columns.surface, TileSurface::None)
        })
        .map(|(key, columns)| (priority(key.x, key.z, key.level, focus, span), key, columns))
        .collect();
    if available.len() > limit {
        available.select_nth_unstable_by_key(limit, |v| v.0);
        available.truncate(limit);
    }
    available.sort_unstable_by_key(|v| v.0);
    available
        .into_iter()
        .take(limit)
        .map(|(_, key, columns)| (*key, Arc::clone(columns)))
        .collect()
}
