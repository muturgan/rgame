//! Protocol and map logic shared between the client and the authoritative server.
//!
//! The server owns all player state: clients only send [`InputState`] messages
//! and render whatever the server replicates back ([`PlayerPosition`],
//! [`PlayerFlip`], [`PlayerMoving`], [`PlayerSlot`]).
//!
//! Map handling: the client renders the Tiled map via `bevy_ecs_tiled`; the
//! server parses the same file with the renderer-free `tiled` crate. Both build
//! an [`IsoMap`] for walkability using the map math from `bevy_ecs_tilemap`.

use core::net::{IpAddr, Ipv4Addr, SocketAddr};

use bevy::prelude::*;
// Re-export so the server can name the tilemap math types without pulling in
// its own dependency.
pub use bevy_ecs_tilemap;
use bevy_ecs_tilemap::prelude::{
    TilemapAnchor, TilemapGridSize, TilemapSize, TilemapTileSize, TilemapType,
};
use lightyear::prelude::*;
use serde::{Deserialize, Serialize};

pub const SERVER_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000);
pub const MAP_PATH: &str = "maps/test.tmx";
pub const MAP_ANCHOR: TilemapAnchor = TilemapAnchor::Center;
pub const PLAYER_SPEED: f32 = 80.0;
pub const PLAYER_SPRITE_Z: f32 = 20.0;
pub const SPAWN_TILE: (u32, u32) = (8, 8);
pub const TICK_HZ: f64 = 64.0;

/// Reliable ordered channel used for both inputs and the welcome handshake.
pub struct MainChannel;

/// Movement input of one client, sent to the server whenever it changes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub struct InputState {
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
}

impl InputState {
    pub fn direction(&self) -> Vec2 {
        let mut direction = Vec2::ZERO;
        if self.up {
            direction.y += 1.0;
        }
        if self.down {
            direction.y -= 1.0;
        }
        if self.left {
            direction.x -= 1.0;
        }
        if self.right {
            direction.x += 1.0;
        }
        direction
    }

    pub fn is_idle(&self) -> bool {
        *self == InputState::default()
    }
}

/// Server -> client: which player slot this connection controls.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Welcome(pub u32);

/// Client -> server liveness signal, sent periodically. The server drops
/// players whose connection stops sending these.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub struct Heartbeat;

/// Client -> server: "I am leaving now". Raw links send no disconnect packet,
/// so this explicit message is what makes the server drop the player instantly.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub struct Goodbye;

/// Server -> all clients: the player with this slot has left the game.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct PlayerLeft(pub u32);

// --- Replicated player state (owned by the server) ---

#[derive(
    Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default, Deref, DerefMut,
)]
pub struct PlayerPosition(pub Vec2);

#[derive(
    Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default, Deref, DerefMut,
)]
pub struct PlayerFlip(pub bool);

#[derive(
    Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default, Deref, DerefMut,
)]
pub struct PlayerMoving(pub bool);

#[derive(
    Component, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default, Deref, DerefMut,
)]
pub struct PlayerSlot(pub u32);

/// Registers everything both peers need to talk to each other.
///
/// Must be added *after* `ClientPlugins` / `ServerPlugins`.
pub struct SharedPlugin;

impl Plugin for SharedPlugin {
    fn build(&self, app: &mut App) {
        app.register_message::<InputState>()
            .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<Welcome>()
            .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<Heartbeat>()
            .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<Goodbye>()
            .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<PlayerLeft>()
            .add_direction(NetworkDirection::Bidirectional);

        app.add_channel::<MainChannel>(ChannelSettings {
            mode: ChannelMode::OrderedReliable(ReliableSettings::default()),
            ..default()
        })
        .add_direction(NetworkDirection::Bidirectional);

        app.component::<PlayerPosition>().replicate();
        app.component::<PlayerFlip>().replicate();
        app.component::<PlayerMoving>().replicate();
        app.component::<PlayerSlot>().replicate();
    }
}

// --- Map helpers ---

/// Walkability and geometry of the currently loaded Tiled map.
#[derive(Resource)]
pub struct IsoMap {
    pub size: TilemapSize,
    pub grid: TilemapGridSize,
    pub tile_size: TilemapTileSize,
    pub map_type: TilemapType,
    /// Indexed as `tiled_y * width + tiled_x`, in Tiled coordinates (y grows downwards).
    pub walkable: Vec<bool>,
}

impl IsoMap {
    pub const fn new(
        size: TilemapSize,
        grid: TilemapGridSize,
        tile_size: TilemapTileSize,
        map_type: TilemapType,
        walkable: Vec<bool>,
    ) -> Self {
        Self {
            size,
            grid,
            tile_size,
            map_type,
            walkable,
        }
    }

    /// World position of the player spawn tile ([`SPAWN_TILE`], Tiled coords).
    pub fn spawn_world_pos(&self) -> Vec2 {
        let spawn_tile =
            bevy_ecs_tilemap::prelude::TilePos::new(SPAWN_TILE.0, self.size.y - 1 - SPAWN_TILE.1);
        spawn_tile.center_in_world(
            &self.size,
            &self.grid,
            &self.tile_size,
            &self.map_type,
            &MAP_ANCHOR,
        )
    }

    pub fn is_walkable(&self, world: Vec2) -> bool {
        use bevy_ecs_tilemap::prelude::TilePos;

        let Some(pos) = TilePos::from_world_pos(
            &world,
            &self.size,
            &self.grid,
            &self.tile_size,
            &self.map_type,
            &MAP_ANCHOR,
        ) else {
            return false;
        };

        // bevy_ecs_tilemap uses y-up tile coordinates, Tiled data is y-down.
        let tiled_y = self.size.y - 1 - pos.y;
        let index = (tiled_y * self.size.x + pos.x) as usize;

        self.walkable.get(index).is_some_and(|walkable| *walkable)
    }
}
