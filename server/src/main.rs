//! Authoritative headless server.
//!
//! Parses the Tiled map with the renderer-free `tiled` crate, listens for UDP
//! clients and owns all player state. Clients only send their input; the server
//! moves the players and replicates the result back to everyone.
//!
//! Run: `cargo run -p server` (from anywhere; the map path is absolute).

use core::time::Duration;
use std::{collections::HashMap, path::PathBuf};

use bevy::{app::ScheduleRunnerPlugin, prelude::*};
use lightyear::prelude::{client::*, server::*, *};
use shared::{
    Goodbye, Heartbeat, InputState, IsoMap, MainChannel, PlayerFlip, PlayerLeft, PlayerMoving,
    PlayerPosition, PlayerSlot, SERVER_ADDR, SharedPlugin, TICK_HZ, Welcome,
    bevy_ecs_tilemap::prelude::{
        IsoCoordSystem, TilemapGridSize, TilemapSize, TilemapTileSize, TilemapType,
    },
};
use thiserror::Error;

/// Everything that can go wrong before the app even starts.
#[derive(Debug, Error)]
enum ServerError {
    #[error("failed to locate assets/maps/test.tmx")]
    MapNotFound(#[from] std::io::Error),
    #[error("failed to parse assets/maps/test.tmx")]
    MapParse(#[from] tiled::Error),
}

/// Per-connection server-side state.
#[derive(Component, Default)]
struct ServerPlayer {
    input: InputState,
}

/// Link entity -> player entity.
#[derive(Resource, Default)]
struct LinkPlayers(HashMap<Entity, Entity>);

/// Slots currently taken by connected players.
#[derive(Resource, Default)]
struct UsedSlots(std::collections::HashSet<u32>);

/// World position where new players spawn.
#[derive(Resource)]
struct SpawnPos(Vec2);

/// Link entity -> elapsed server time of the last received heartbeat.
#[derive(Resource, Default)]
struct Heartbeats(HashMap<Entity, f64>);

/// Slots of players that left and still need a `PlayerLeft` broadcast.
#[derive(Resource, Default)]
struct PendingLeft(Vec<u32>);

/// Seconds without a heartbeat before a client is considered gone.
const HEARTBEAT_TIMEOUT_SECS: f64 = 5.0;

fn main() -> Result<(), ServerError> {
    info!("server: starting (binding {SERVER_ADDR})");
    let (iso_map, spawn) = load_map_data()?;
    info!(
        "server: Map loaded: {:?}, spawn at {spawn} (walkable: {})",
        iso_map.size,
        iso_map.is_walkable(spawn)
    );

    App::new()
        .add_plugins(
            MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::from_secs_f64(
                1.0 / 60.0,
            ))),
        )
        // Lightyear uses bevy_state internally; headless apps must add it explicitly.
        .add_plugins(bevy::state::app::StatesPlugin)
        .add_plugins(bevy::log::LogPlugin::default())
        .add_plugins(ServerPlugins {
            tick_duration: Duration::from_secs_f64(1.0 / TICK_HZ),
        })
        .add_plugins(SharedPlugin)
        .init_resource::<LinkPlayers>()
        .init_resource::<UsedSlots>()
        .init_resource::<Heartbeats>()
        .init_resource::<PendingLeft>()
        .insert_resource(iso_map)
        .insert_resource(SpawnPos(spawn))
        .add_observer(handle_connect)
        .add_observer(handle_disconnect)
        .add_systems(Startup, start_listener)
        .add_systems(
            Update,
            (
                send_welcome,
                broadcast_player_left,
                receive_inputs,
                receive_goodbye,
                receive_heartbeats,
                check_heartbeat_timeouts,
                move_players,
            ),
        )
        .run();
    Ok(())
}

/// Parse the Tiled map and build the walkable grid.
fn load_map_data() -> Result<(IsoMap, Vec2), ServerError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("assets")
        .join("maps")
        .join("test.tmx")
        .canonicalize()?;
    info!("server: loading map {}", path.display());

    let mut loader = tiled::Loader::new();
    let map = loader.load_tmx_map(&path)?;

    let size = TilemapSize {
        x: map.width,
        y: map.height,
    };
    let grid = TilemapGridSize::new(map.tile_width as f32, map.tile_height as f32);
    // bevy_ecs_tiled uses the largest tile size across tilesets for anchors;
    // mirror that so both peers agree on world coordinates.
    let mut tile_size = TilemapTileSize::new(map.tile_width as f32, map.tile_height as f32);
    for tileset in map.tilesets() {
        tile_size.x = tile_size.x.max(tileset.tile_width as f32);
        tile_size.y = tile_size.y.max(tileset.tile_height as f32);
    }
    let map_type = TilemapType::Isometric(IsoCoordSystem::Diamond);

    let mut walkable = vec![false; (size.x * size.y) as usize];
    for layer in map.layers() {
        let Some(tiled::TileLayer::Finite(tiles)) = layer.as_tile_layer() else {
            continue;
        };
        for y in 0..size.y as i32 {
            for x in 0..size.x as i32 {
                let id = tiles.get_tile(x, y).map(|tile| tile.id());
                let cell = &mut walkable[(y * size.x as i32 + x) as usize];
                match layer.name.as_str() {
                    // In this map: ground ids >= 88 are water, ids 55..=65 are
                    // rocks; both are impassable.
                    "ground" => {
                        *cell = id.is_some_and(|id| !(55..=65).contains(&id) && id < 88);
                    }
                    // Decorations: only rock tiles block movement.
                    "objects" if id.is_some_and(|id| (55..=65).contains(&id)) => {
                        *cell = false;
                    }
                    _ => {}
                }
            }
        }
    }

    let iso_map = IsoMap::new(size, grid, tile_size, map_type, walkable);
    let spawn = iso_map.spawn_world_pos();
    Ok((iso_map, spawn))
}

/// Start accepting connections.
fn start_listener(mut commands: Commands) {
    info!("server: spawning UDP listener on {}", SERVER_ADDR);
    let server = commands
        .spawn((RawServer, LocalAddr(SERVER_ADDR), ServerUdpIo))
        .id();
    commands.trigger(Start { entity: server });
}

fn handle_connect(
    trigger: On<Add<Connected>>,
    mut commands: Commands,
    spawn_pos: Option<Res<SpawnPos>>,
    mut used_slots: ResMut<UsedSlots>,
    mut links: ResMut<LinkPlayers>,
    mut heartbeats: ResMut<Heartbeats>,
    time: Res<Time>,
) {
    let link = trigger.entity;
    commands.entity(link).insert(ReplicationSender);

    // Smallest unused slot, so reconnects reuse freed numbers.
    let slot = (0..)
        .find(|slot| !used_slots.0.contains(slot))
        .expect("slot overflow");
    used_slots.0.insert(slot);

    let position = spawn_pos.map(|spawn| spawn.0).unwrap_or_default();
    let player = commands
        .spawn((
            ServerPlayer::default(),
            PlayerPosition(position),
            PlayerFlip(false),
            PlayerMoving(false),
            PlayerSlot(slot),
            Replicate::to_clients(NetworkTarget::All),
        ))
        .id();

    links.0.insert(link, player);
    heartbeats.0.insert(link, time.elapsed_secs_f64());
    info!("server: Client connected: link {link}, player {player}, slot {slot}");
}

fn handle_disconnect(
    trigger: On<Add<Disconnected>>,
    mut links: ResMut<LinkPlayers>,
    mut heartbeats: ResMut<Heartbeats>,
    mut pending_left: ResMut<PendingLeft>,
    mut used_slots: ResMut<UsedSlots>,
    players: Query<&PlayerSlot>,
    mut commands: Commands,
) {
    heartbeats.0.remove(&trigger.entity);
    if let Some(player) = links.0.remove(&trigger.entity) {
        if let Ok(&PlayerSlot(slot)) = players.get(player) {
            pending_left.0.push(slot);
            used_slots.0.remove(&slot);
        }
        commands.entity(player).despawn();
        info!("server: Client disconnected: player {player} despawned, slot freed");
    }
}

/// Tell every connected client which player slots have left, so they can
/// remove the sprites right away instead of waiting for replicated despawns.
fn broadcast_player_left(
    mut pending: ResMut<PendingLeft>,
    mut links: Query<&mut MessageSender<PlayerLeft>, With<Connected>>,
) {
    for slot in pending.0.drain(..) {
        for sender in links.iter_mut() {
            sender.into_inner().send::<MainChannel>(PlayerLeft(slot));
        }
        info!("server: broadcast PlayerLeft({slot})");
    }
}

/// Tell every freshly connected client which slot it controls.
fn send_welcome(
    mut new_links: Query<(Entity, &mut MessageSender<Welcome>), Added<Connected>>,
    links: Res<LinkPlayers>,
    players: Query<&PlayerSlot>,
) {
    for (link, mut sender) in &mut new_links {
        let Some(&player) = links.0.get(&link) else {
            continue;
        };
        let Ok(&PlayerSlot(slot)) = players.get(player) else {
            continue;
        };
        sender.send::<MainChannel>(Welcome(slot));
        info!("server: Sent Welcome({slot}) to link {link}");
    }
}

fn receive_inputs(
    mut links: Query<(Entity, &mut MessageReceiver<InputState>), With<Connected>>,
    link_players: Res<LinkPlayers>,
    mut players: Query<&mut ServerPlayer>,
) {
    for (link, mut receiver) in &mut links {
        let Some(&player) = link_players.0.get(&link) else {
            continue;
        };
        let Ok(mut server_player) = players.get_mut(player) else {
            continue;
        };
        for message in receiver.receive() {
            server_player.input = message;
        }
    }
}

/// The authoritative movement: same rules the old single-player client used.
fn move_players(
    time: Res<Time>,
    map: Option<Res<IsoMap>>,
    mut players: Query<(
        &mut PlayerPosition,
        &mut PlayerFlip,
        &mut PlayerMoving,
        &ServerPlayer,
    )>,
) {
    let Some(map) = map.as_ref() else {
        return;
    };

    for (mut position, mut flip, mut moving, server_player) in &mut players {
        let direction = server_player.input.direction().normalize_or_zero();
        if direction == Vec2::ZERO {
            **moving = false;
            continue;
        }

        **moving = true;

        let step = direction * shared::PLAYER_SPEED * time.delta_secs();
        let current = **position;

        let target = current + step;
        if map.is_walkable(target) {
            **position = target;
        } else if map.is_walkable(current + Vec2::new(step.x, 0.0)) {
            position.x += step.x;
        } else if map.is_walkable(current + Vec2::new(0.0, step.y)) {
            position.y += step.y;
        }

        if direction.x.abs() > 0.01 {
            **flip = direction.x < 0.0;
        }
    }
}

fn receive_heartbeats(
    time: Res<Time>,
    mut links: Query<(Entity, &mut MessageReceiver<Heartbeat>), With<Connected>>,
    mut heartbeats: ResMut<Heartbeats>,
) {
    for (link, mut receiver) in &mut links {
        let mut received = false;
        for message in receiver.receive() {
            let _ = message;
            received = true;
        }
        if received {
            heartbeats.0.insert(link, time.elapsed_secs_f64());
        }
    }
}

/// Disconnect immediately when a client says goodbye (Esc / window close).
/// `(link entity, goodbye receiver)` restricted to live links.
type GoodbyeLink<'w> = (Entity, &'w mut MessageReceiver<Goodbye>);

fn receive_goodbye(mut links: Query<GoodbyeLink<'_>>, mut commands: Commands) {
    for (link, mut receiver) in &mut links {
        for message in receiver.receive() {
            let _ = message;
            info!("server: Goodbye received from link {link}");
            commands.entity(link).insert(Disconnected {
                reason: DisconnectedReason::ByPeer(Some("goodbye".into())),
            });
            commands.entity(link).despawn();
        }
    }
}

/// Drop players whose client stopped sending heartbeats (crashed/killed
/// process). Mark the link `Disconnected` so the usual cleanup observer runs.
fn check_heartbeat_timeouts(
    time: Res<Time>,
    links: Query<Entity, With<Connected>>,
    heartbeats: Res<Heartbeats>,
    mut commands: Commands,
) {
    let now = time.elapsed_secs_f64();
    for link in &links {
        let Some(&last) = heartbeats.0.get(&link) else {
            continue;
        };
        if now - last > HEARTBEAT_TIMEOUT_SECS {
            warn!("server: heartbeat timeout for link {link}, kicking");
            commands.entity(link).insert(Disconnected {
                reason: DisconnectedReason::LinkFailed(UnlinkReason::TransportError(
                    "heartbeat timeout".into(),
                )),
            });
            commands.entity(link).despawn();
        }
    }
}
