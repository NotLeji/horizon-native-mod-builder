//! Sound Physics Remastered for Horizon: slice 1, the pure sound physics
//! (per-block materials, direct-path occlusion raymarching, raytraced reverb
//! estimation). A Rust port of [Sound Physics Remastered]
//! (https://github.com/henkelmax/Sound-Physics-Remastered), henkelmax,
//! GPL-3.0-only. Nothing calls the physics yet: Horizon's native mod API has
//! no sound playback hook (horizon-rust/horizon #10444), so the client glue
//! lands with that surface; world access for the raymarcher rides world
//! snapshots (horizon-rust/horizon #10152).

pub mod runtime;

use mod_api::Hooks;

#[derive(Default)]
struct Mod;

#[mod_api::horizon_mod]
impl Hooks for Mod {}
