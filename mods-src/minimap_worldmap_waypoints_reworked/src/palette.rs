// SPDX-License-Identifier: GPL-3.0-only
use mod_api::{
    BlockSprites, BlockState, ClientHost, Direction, FaceSprite, Identifier, PackType, TintSource,
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Cursor,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub struct SurfaceColor {
    pub rgb: u32,
    pub tint: Option<TintSource>,
    pub tint_state: Option<(BlockState, i32)>,
}

impl SurfaceColor {
    pub fn tinted(self, live: Option<u32>, tint: impl FnOnce(TintSource) -> Option<u32>) -> u32 {
        let tint = live.unwrap_or_else(|| match self.tint {
            Some(TintSource::Fixed(rgb)) => rgb,
            Some(source) => tint(source).unwrap_or(0x00ff_ffff),
            None => 0x00ff_ffff,
        });
        let channel = |shift: u32| ((self.rgb >> shift) & 255) * ((tint >> shift) & 255) / 255;
        (channel(16) << 16) | (channel(8) << 8) | channel(0)
    }
}

pub type SurfacePalette = Arc<Vec<Option<SurfaceColor>>>;

struct DecodeRequest {
    bytes: Vec<u8>,
    animated: bool,
    result: mpsc::SyncSender<Option<u32>>,
}

struct Decoder {
    queue: mpsc::SyncSender<DecodeRequest>,
    worker: JoinHandle<()>,
}

fn decoder() -> &'static Mutex<Option<Decoder>> {
    static DECODER: OnceLock<Mutex<Option<Decoder>>> = OnceLock::new();
    DECODER.get_or_init(|| Mutex::new(None))
}

impl Decoder {
    fn new() -> Option<Self> {
        let (queue, requests) = mpsc::sync_channel::<DecodeRequest>(1);
        let worker = thread::Builder::new()
            .name("map-texture-decode".into())
            .spawn(move || {
                while let Ok(request) = requests.recv() {
                    let _timing = crate::runtime::profiling::measure("surface-texture-decode");
                    let color = average_texture(&request.bytes, request.animated);
                    let _ = request.result.try_send(color);
                }
            })
            .ok()?;
        Some(Self { queue, worker })
    }
}

pub fn shutdown() {
    if let Some(Decoder { queue, worker }) =
        decoder().lock().unwrap_or_else(|e| e.into_inner()).take()
    {
        drop(queue);
        let _ = worker.join();
    }
}

struct PendingTexture {
    name: String,
    color: mpsc::Receiver<Option<u32>>,
}

pub struct PaletteBuild {
    pending: VecDeque<u32>,
    faces: VecDeque<(u32, BlockState, BlockSprites)>,
    textures: BTreeMap<String, Option<u32>>,
    colors: Vec<Option<SurfaceColor>>,
    published: bool,
    texture: Option<PendingTexture>,
}

impl PaletteBuild {
    pub fn new(states: usize, pending: VecDeque<u32>) -> Self {
        Self {
            pending,
            faces: VecDeque::new(),
            textures: BTreeMap::new(),
            colors: vec![None; states],
            published: false,
            texture: None,
        }
    }

    /// Resolve a small batch each frame. Publish common terrain first, then
    /// a complete palette. Pending terrain jobs keep their own immutable copy.
    pub fn advance(
        &mut self,
        host: &dyn ClientHost,
        resolve: impl Fn(u32) -> Option<BlockState>,
    ) -> Option<(SurfacePalette, bool)> {
        let start = Instant::now();
        if let Some(texture) = &self.texture {
            let color = match texture.color.try_recv() {
                Ok(color) => color,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => None,
            };
            let texture = self.texture.take().unwrap();
            self.textures.insert(texture.name, color);
        }
        if self.faces.is_empty() {
            let count = self.pending.len().min(32);
            let (ids, states): (Vec<_>, Vec<_>) = self
                .pending
                .drain(..count)
                .filter_map(|id| Some((id, resolve(id)?)))
                .unzip();
            if !states.is_empty() {
                self.faces.extend(
                    ids.into_iter()
                        .zip(states.iter().copied().zip(host.block_sprites(&states)))
                        .filter_map(|(id, (state, sprites))| Some((id, state, sprites?))),
                );
            }
        }
        while let Some((id, state, model)) = self.faces.pop_front() {
            if let Some(face) = surface_face(&model) {
                let color = if let Some(color) = self.textures.get(&face.texture) {
                    *color
                } else {
                    let mut decoder = decoder().lock().unwrap_or_else(|e| e.into_inner());
                    if decoder.is_none() {
                        *decoder = Decoder::new();
                    }
                    let mut color = None;
                    if let Some(texture) = texture_resource(&face.texture)
                        && let Some(bytes) = host.resource(PackType::ClientResources, &texture)
                    {
                        if let Some(decoder) = decoder.as_ref() {
                            let (result, answer) = mpsc::sync_channel(1);
                            let pending = PendingTexture {
                                name: face.texture.clone(),
                                color: answer,
                            };
                            if decoder
                                .queue
                                .try_send(DecodeRequest {
                                    bytes,
                                    animated: face.sprite.animated,
                                    result,
                                })
                                .is_ok()
                            {
                                self.texture = Some(pending);
                            }
                            self.faces.push_front((id, state, model));
                            return None;
                        }
                        color = average_texture(&bytes, face.sprite.animated);
                    }
                    self.textures.insert(face.texture.clone(), color);
                    color
                };
                self.colors[id as usize] = color.map(|rgb| SurfaceColor {
                    rgb,
                    tint: face.tint,
                    tint_state: (face.tint_index >= 0).then_some((state, face.tint_index)),
                });
            }
            if start.elapsed() >= Duration::from_millis(2) {
                break;
            }
        }
        if !self.faces.is_empty() {
            return None;
        }
        if self.pending.is_empty() {
            return Some((Arc::new(std::mem::take(&mut self.colors)), true));
        }
        if !self.published {
            self.published = true;
            return Some((Arc::new(self.colors.clone()), false));
        }
        None
    }
}

fn surface_face(model: &BlockSprites) -> Option<&FaceSprite> {
    model.sides[Direction::Up as usize]
        .iter()
        .min_by(|a, b| a.inset.total_cmp(&b.inset))
        .or_else(|| model.sides.iter().find_map(|side| side.first()))
}

pub(crate) fn texture_resource(texture: &str) -> Option<Identifier> {
    let sprite = Identifier::parse(texture).ok()?;
    Identifier::from_parts(
        sprite.namespace(),
        &format!("textures/{}.png", sprite.path()),
    )
    .ok()
}

pub(crate) fn decode_texture(bytes: &[u8]) -> Option<(png::OutputInfo, Vec<u8>)> {
    const MAX_DECODED_BYTES: usize = 16 << 20;
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: MAX_DECODED_BYTES,
        },
    );
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let len = reader.output_buffer_size()?;
    if len > MAX_DECODED_BYTES {
        return None;
    }
    let mut pixels = vec![0; len];
    let info = reader.next_frame(&mut pixels).ok()?;
    Some((info, pixels))
}

pub(crate) fn pixel_rgba(pixel: &[u8]) -> [u8; 4] {
    match *pixel {
        [gray] => [gray, gray, gray, 255],
        [gray, alpha] => [gray, gray, gray, alpha],
        [red, green, blue] => [red, green, blue, 255],
        [red, green, blue, alpha] => [red, green, blue, alpha],
        _ => [0; 4],
    }
}

fn average_texture(bytes: &[u8], animated: bool) -> Option<u32> {
    let (info, pixels) = decode_texture(bytes)?;
    let rows = if animated {
        info.height.min(info.width)
    } else {
        info.height
    };
    let pixels = &pixels[..info.line_size * rows as usize];
    let mut sum = [0u64; 3];
    let mut weight = 0u64;
    for pixel in pixels.chunks_exact(info.color_type.samples()) {
        let [red, green, blue, alpha] = pixel_rgba(pixel);
        let alpha = u64::from(alpha);
        for (total, value) in sum.iter_mut().zip([red, green, blue]) {
            *total += u64::from(value) * alpha;
        }
        weight += alpha;
    }
    if weight == 0 {
        return None;
    }
    let [red, green, blue] = sum.map(|value| (value / weight) as u32);
    Some((red << 16) | (green << 8) | blue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_color_uses_the_resolved_texture_and_multiplies_the_model_tint() {
        let id = texture_resource("pack:block/grass_top").unwrap();
        assert_eq!(id.to_string(), "pack:textures/block/grass_top.png");
        assert_eq!(
            texture_resource("block/dirt").unwrap().to_string(),
            "minecraft:textures/block/dirt.png"
        );
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[128, 128, 128, 255, 255, 255, 255, 0])
                .unwrap();
        }
        let rgb = average_texture(&bytes, false).unwrap();
        assert_eq!(rgb, 0x808080);
        let grass = SurfaceColor {
            rgb,
            tint: Some(TintSource::Grass),
            tint_state: None,
        };
        assert_eq!(grass.tinted(None, |_| Some(0x78aa50)), 0x3c5528);
        assert_eq!(grass.tinted(Some(0x408040), |_| unreachable!()), 0x204020);
        let untinted = SurfaceColor {
            rgb: 0x654321,
            tint: None,
            tint_state: None,
        };
        assert_eq!(untinted.tinted(None, |_| unreachable!()), 0x654321);
    }
}
