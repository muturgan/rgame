//! Client: renders the Tiled map and replicated players, sends local input to
//! the authoritative server. All movement happens server-side.

#[cfg(feature = "embedded")]
#[cfg(not(feature = "embedded"))]
use std::path::PathBuf;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(feature = "dev")]
use bevy::render::view::screenshot::{Screenshot, save_to_disk};
use bevy::{
    asset::AssetPlugin,
    camera::ScalingMode,
    prelude::*,
    sprite::Anchor,
    text::FontSize,
    window::{WindowCloseRequested, WindowResolution},
};
use bevy_ecs_tiled::prelude::*;
use lightyear::prelude::{client::*, *};
use shared::{
    Goodbye, Heartbeat, InputState, MainChannel, PLAYER_SPRITE_Z, PlayerFlip, PlayerLeft,
    PlayerMoving, PlayerPosition, PlayerSlot, SERVER_ADDR, SharedPlugin, TICK_HZ, Welcome,
};
use thiserror::Error;

const PLAYER_TEXTURE: &str = "isometrictilemap/IsoCharacter.png";
/// Max seconds to wait for the disconnect handshake before force-exiting.
const EXIT_GRACE_SECS: f64 = 1.0;
/// Seconds between sending `Goodbye` and triggering the local `Disconnect`,
/// so the goodbye message actually reaches the server first.
const GOODBYE_FLUSH_SECS: f64 = 0.25;
/// Seconds to keep the socket open after a local disconnect, so any remaining
/// packets reach the server before the process exits.
const DISCONNECT_FLUSH_SECS: f64 = 0.2;
const CAMERA_VIEW_HEIGHT: f32 = 160.0;
#[cfg(feature = "dev")]
const SCREENSHOT_PATH: &str = "screenshot.png";

/// Local smoothing state for one replicated player's visual sprite.
#[derive(Component)]
struct PlayerVisual {
    pos: Vec2,
    walk_animation: Timer,
}

/// Which player slot this client controls (received via `Welcome`).
#[derive(Resource, Default)]
struct LocalSlot(Option<u32>);

/// Server player entity -> local visual sprite entity.
#[derive(Resource, Default)]
struct Visuals(HashMap<Entity, Entity>);

/// Only used in the non-embedded build (embedded mode has no fallible setup).
#[cfg_attr(feature = "embedded", allow(dead_code))]
#[derive(Debug, Error)]
enum ClientError {
    #[error("failed to locate the workspace assets directory")]
    AssetsNotFound(#[from] std::io::Error),
    #[error("failed to install signal handlers: {0}")]
    SignalHandler(String),
}

/// Set by SIGINT/SIGTERM handlers so Ctrl+C and `kill` disconnect gracefully
/// instead of dropping the socket and leaving a zombie player for 5 seconds.
#[derive(Resource, Clone)]
struct ShutdownSignal(Arc<AtomicBool>);

/// Embedded asset source used with `--features embedded`.
///
/// Wraps [`bevy_embedded_assets`]' reader and normalizes `..` segments in
/// asset paths: map assets reference tilesets via relative paths like
/// `maps/../tiled-resources/...`, while the embedded registry stores keys
/// relative to the assets root. Directory listing is not supported (the game
/// loads assets by exact path only).
#[cfg(feature = "embedded")]
mod embedded {
    use std::{
        borrow::Cow,
        path::{Component, Path, PathBuf},
    };

    use bevy::{
        asset::io::{
            AssetReader, AssetReaderError, AssetSourceBuilder, AssetSourceId, ErasedAssetReader,
            PathStream, Reader, SliceReader,
        },
        prelude::*,
    };
    use bevy_embedded_assets::EmbeddedAssetReader;

    pub struct NormalizingReader {
        inner: EmbeddedAssetReader,
    }

    impl NormalizingReader {
        pub fn boxed() -> Box<dyn ErasedAssetReader> {
            Box::new(Self {
                inner: EmbeddedAssetReader::preloaded(),
            })
        }

        fn normalize<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
            if !path.components().any(|c| c == Component::ParentDir) {
                return Cow::Borrowed(path);
            }
            let mut out = PathBuf::new();
            for component in path.components() {
                match component {
                    Component::ParentDir => {
                        out.pop();
                    }
                    other => out.push(other.as_os_str()),
                }
            }
            Cow::Owned(out)
        }
    }

    impl AssetReader for NormalizingReader {
        async fn read<'a>(&'a self, path: &'a Path) -> Result<impl Reader + 'a, AssetReaderError> {
            let bytes = self.inner.load_path_sync(&self.normalize(path))?;
            // `DataReader` wraps `&'static [u8]`, so `SliceReader` needs no copy
            // and no lifetime tied to the normalized path.
            Ok(SliceReader::new(bytes.0))
        }

        /// No `.meta` files exist in our assets; the server treats `NotFound`
        /// as "default meta", matching the stock embedded reader's behavior.
        async fn read_meta<'a>(
            &'a self,
            path: &'a Path,
        ) -> Result<SliceReader<'static>, AssetReaderError> {
            Err(AssetReaderError::NotFound(path.to_path_buf()))
        }

        /// Not supported: the game never loads whole directories.
        async fn read_directory<'a>(
            &'a self,
            path: &'a Path,
        ) -> Result<Box<PathStream>, AssetReaderError> {
            Err(AssetReaderError::NotFound(path.to_path_buf()))
        }

        /// Not supported: see `read_directory`.
        async fn is_directory<'a>(&'a self, path: &'a Path) -> Result<bool, AssetReaderError> {
            Ok(self.inner.load_path_sync(path).is_ok())
        }
    }

    /// Register the embedded reader as the default asset source.
    /// Must be called before `AssetPlugin` is added.
    pub fn register(app: &mut App) {
        app.register_asset_source(
            AssetSourceId::Default,
            AssetSourceBuilder::new(NormalizingReader::boxed)
                .with_processed_reader(NormalizingReader::boxed),
        );
    }
}

/// In embedded mode `main` has no fallible operations left, so the `Result`
/// return (kept for the non-embedded build) is intentionally allowed here.
#[cfg_attr(feature = "embedded", allow(clippy::unnecessary_wraps))]
fn main() -> Result<(), ClientError> {
    info!("client: starting (server is {SERVER_ADDR})");
    let shutdown = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&shutdown))
            .map_err(|e| ClientError::SignalHandler(e.to_string()))?;
    }
    let mut app = App::new();
    app.insert_resource(ShutdownSignal(Arc::clone(&shutdown)));

    // `--features embedded`: assets are baked into the binary at compile time
    // and the default asset source is replaced entirely. Otherwise read them
    // from the workspace `assets/` folder (needed for hot-reload in dev).
    #[cfg(feature = "embedded")]
    embedded::register(&mut app);

    let asset_plugin = {
        #[cfg(not(feature = "embedded"))]
        {
            // Assets live at the workspace root, next to the client crate.
            let assets_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("assets")
                .canonicalize()?;
            AssetPlugin {
                file_path: assets_path.to_string_lossy().into_owned(),
                ..default()
            }
        }
        #[cfg(feature = "embedded")]
        AssetPlugin::default()
    };

    app.add_plugins(
        DefaultPlugins
            .set(asset_plugin)
            .set(ImagePlugin::default_nearest())
            .set(WindowPlugin {
                primary_window: Some(Window {
                    title: "Isometric prototype".to_string(),
                    resolution: WindowResolution::new(1280, 720),
                    ..default()
                }),
                ..default()
            }),
    )
    .add_plugins(TiledPlugin::default())
    .add_plugins(ClientPlugins {
        tick_duration: Duration::from_secs_f64(1.0 / TICK_HZ),
    })
    .add_plugins(SharedPlugin)
    .init_resource::<LocalSlot>()
    .init_resource::<Visuals>()
    .add_observer(spawn_player_visual)
    .add_observer(despawn_player_visual)
    .add_systems(Startup, (setup, connect))
    .add_systems(
        Update,
        (
            read_welcome,
            log_connection,
            send_input,
            send_heartbeat,
            receive_player_left,
            update_player_visuals,
            follow_camera,
            graceful_exit,
        )
            .chain(),
    );

    #[cfg(feature = "dev")]
    if std::env::var_os("BEVY_SHOT").is_some() {
        app.add_systems(Update, auto_screenshot);
    }

    app.run();
    Ok(())
}

fn setup(mut commands: Commands, asset_server: Res<AssetServer>) {
    commands.insert_resource(ClearColor(Color::srgb_u8(24, 27, 38)));

    commands.spawn((
        Text::new("WASD / arrows / numpad (incl. diagonals) - walk\nEsc - quit"),
        TextFont {
            font_size: FontSize::Px(18.0),
            ..default()
        },
        TextColor(Color::srgb_u8(225, 230, 240)),
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(12.0),
            left: Val::Px(12.0),
            ..default()
        },
    ));

    commands.spawn((
        Camera2d,
        Projection::Orthographic(OrthographicProjection {
            scaling_mode: ScalingMode::FixedVertical {
                viewport_height: CAMERA_VIEW_HEIGHT,
            },
            ..OrthographicProjection::default_2d()
        }),
    ));

    commands.spawn((
        TiledMap(asset_server.load(shared::MAP_PATH)),
        shared::MAP_ANCHOR,
        // Isometric maps need per-row chunks so tall tiles are sorted correctly.
        TilemapRenderSettings {
            render_chunk_size: UVec2::new(64, 1),
            y_sort: true,
        },
    ));
}

/// Spawn the client entity that connects to the authoritative server.
fn connect(mut commands: Commands) {
    // Port 0: the OS picks a free port, so several clients can run at once.
    let client = commands
        .spawn((
            Client,
            LocalAddr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            PeerAddr(SERVER_ADDR),
            Link::default(),
            ReplicationReceiver,
            RawClient,
            UdpIo::default(),
        ))
        .id();
    commands.trigger(Connect { entity: client });
    info!("client: connection entity {client} spawned, Connect triggered");
}

fn read_welcome(
    welcome: Single<(Entity, &mut MessageReceiver<Welcome>), With<Client>>,
    mut slot: ResMut<LocalSlot>,
) {
    let (_, mut receiver) = welcome.into_inner();
    for message in receiver.receive() {
        slot.0 = Some(message.0);
        info!("This client controls player slot {}", message.0);
    }
}

/// Log connection state changes on the client entity.
fn log_connection(
    connected: Query<(Entity, &Connected), Added<Connected>>,
    disconnected: Query<(Entity, &Disconnected), Added<Disconnected>>,
) {
    for (entity, _) in &connected {
        info!("client: connected ({entity})");
    }
    for (entity, _) in &disconnected {
        warn!("client: disconnected ({entity})");
    }
}

/// Read the keyboard and send input deltas to the server.
fn send_input(
    keys: Res<ButtonInput<KeyCode>>,
    mut sender: Single<&mut MessageSender<InputState>, With<Client>>,
    mut last: Local<InputState>,
) {
    let input = InputState {
        up: keys.any_pressed([
            KeyCode::KeyW,
            KeyCode::ArrowUp,
            KeyCode::Numpad8,
            KeyCode::Numpad7,
            KeyCode::Numpad9,
        ]),
        down: keys.any_pressed([
            KeyCode::KeyS,
            KeyCode::ArrowDown,
            KeyCode::Numpad2,
            KeyCode::Numpad1,
            KeyCode::Numpad3,
        ]),
        left: keys.any_pressed([
            KeyCode::KeyA,
            KeyCode::ArrowLeft,
            KeyCode::Numpad4,
            KeyCode::Numpad7,
            KeyCode::Numpad1,
        ]),
        right: keys.any_pressed([
            KeyCode::KeyD,
            KeyCode::ArrowRight,
            KeyCode::Numpad6,
            KeyCode::Numpad9,
            KeyCode::Numpad3,
        ]),
    };

    if input != *last {
        *last = input;
        sender.send::<MainChannel>(input);
    }
}

/// Tell the server we are alive, so it drops our player if this process dies.
fn send_heartbeat(
    time: Res<Time>,
    mut sender: Single<&mut MessageSender<Heartbeat>, With<Client>>,
    mut next_send: Local<f64>,
) {
    if time.elapsed_secs_f64() >= *next_send {
        *next_send = time.elapsed_secs_f64() + 1.0;
        sender.send::<MainChannel>(Heartbeat);
    }
}

/// Graceful shutdown: disconnect from the server first (Esc or window close),
/// wait until the handshake completes (server acknowledged, link is
/// `Disconnected`) so the player is removed immediately, then exit. A hard
/// deadline guards against a dead network.
fn graceful_exit(
    keys: Res<ButtonInput<KeyCode>>,
    mut close_requested: MessageReader<WindowCloseRequested>,
    signal: Res<ShutdownSignal>,
    client: Single<Entity, With<Client>>,
    sender: Single<&mut MessageSender<Goodbye>, With<Client>>,
    disconnected: Query<(), (With<Client>, With<Disconnected>)>,
    time: Res<Time>,
    mut commands: Commands,
    mut goodbye_sent_at: Local<Option<f64>>,
    mut disconnected_at: Local<Option<f64>>,
    mut disconnect_triggered: Local<bool>,
    mut exit: MessageWriter<AppExit>,
) {
    let now = time.elapsed_secs_f64();

    // Phase 1: send `Goodbye` (raw links send no disconnect packet on their
    // own, and `Disconnect` closes the socket instantly, so the message must
    // get a head start).
    if goodbye_sent_at.is_none()
        && (keys.just_pressed(KeyCode::Escape)
            || close_requested.read().next().is_some()
            || signal.0.load(Ordering::Relaxed))
    {
        sender.into_inner().send::<MainChannel>(Goodbye);
        *goodbye_sent_at = Some(now);
        info!("client: goodbye sent, disconnecting soon");
    }

    // Phase 2: once the goodbye had time to flush, tear the link down.
    if goodbye_sent_at.is_some_and(|at| now >= at + GOODBYE_FLUSH_SECS) && !*disconnect_triggered {
        commands.trigger(Disconnect { entity: *client });
        *disconnect_triggered = true;
    }

    // Phase 3: remember when the local link turned `Disconnected`.
    if disconnected_at.is_none() && *disconnect_triggered && disconnected.contains(*client) {
        *disconnected_at = Some(now);
    }

    // Phase 4: keep the socket open briefly after the local disconnect so any
    // remaining packets reach the server, then exit.
    let flushed = disconnected_at.is_some_and(|at| now >= at + DISCONNECT_FLUSH_SECS);
    if goodbye_sent_at.is_some_and(|at| now >= at + EXIT_GRACE_SECS) || flushed {
        exit.write(AppExit::Success);
    }
}

/// For every replicated player entity, spawn a local root visual sprite.
fn spawn_player_visual(
    trigger: On<Add<PlayerPosition>>,
    positions: Query<&PlayerPosition>,
    mut commands: Commands,
    asset_server: Res<AssetServer>,
    mut atlas_layouts: ResMut<Assets<TextureAtlasLayout>>,
    mut visuals: ResMut<Visuals>,
) {
    let Ok(position) = positions.get(trigger.entity) else {
        return;
    };

    let layout = atlas_layouts.add(TextureAtlasLayout::from_grid(
        UVec2::splat(32),
        5,
        4,
        None,
        None,
    ));

    let visual = commands
        .spawn((
            PlayerVisual {
                pos: **position,
                walk_animation: Timer::from_seconds(0.1, TimerMode::Repeating),
            },
            Sprite::from_atlas_image(
                asset_server.load(PLAYER_TEXTURE),
                TextureAtlas { layout, index: 0 },
            ),
            // Feet are ~10px below the sprite center in the 32x32 frame.
            Anchor(Vec2::new(0.0, -0.32)),
            Transform::from_xyz(position.x, position.y, PLAYER_SPRITE_Z),
        ))
        .id();

    visuals.0.insert(trigger.entity, visual);
    info!(
        "client: spawned visual {visual} for replicated player {} at {}",
        trigger.entity, **position
    );
}

/// Remove a player's visual as soon as the server announces their departure.
fn receive_player_left(
    mut left: Single<&mut MessageReceiver<PlayerLeft>, With<Client>>,
    slots: Query<&PlayerSlot>,
    mut visuals: ResMut<Visuals>,
    mut commands: Commands,
) {
    for message in left.receive() {
        let slot = message.0;
        let mut removed = None;
        for (&player, &visual) in visuals.0.iter() {
            if slots
                .get(player)
                .is_ok_and(|player_slot| **player_slot == slot)
            {
                removed = Some((player, visual));
                break;
            }
        }
        if let Some((player, visual)) = removed {
            visuals.0.remove(&player);
            commands.entity(visual).despawn();
            info!("client: removed visual {visual} for departed slot {slot}");
        }
    }
}

/// Remove the visual sprite when its player is gone.
fn despawn_player_visual(
    trigger: On<Remove<PlayerPosition>>,
    mut visuals: ResMut<Visuals>,
    mut commands: Commands,
) {
    if let Some(visual) = visuals.0.remove(&trigger.entity) {
        commands.entity(visual).despawn();
        info!(
            "client: despawned visual {visual} for player {}",
            trigger.entity
        );
    }
}

/// Smoothly move the visual sprites toward the server-replicated positions.
fn update_player_visuals(
    time: Res<Time>,
    players: Query<(&PlayerPosition, &PlayerFlip, &mut PlayerMoving)>,
    mut sprites: Query<(&mut PlayerVisual, &mut Transform, &mut Sprite)>,
    visuals: Res<Visuals>,
    mut debug_timer: Local<(u32, f32, f32)>,
) {
    let smoothing = 1.0 - (-12.0 * time.delta_secs()).exp();

    for (&player, &visual) in visuals.0.iter() {
        let (Ok((position, flip, moving)), Ok((mut visual_state, mut transform, mut sprite))) =
            (players.get(player), sprites.get_mut(visual))
        else {
            continue;
        };

        visual_state.pos = visual_state.pos.lerp(**position, smoothing);
        transform.translation.x = visual_state.pos.x;
        transform.translation.y = visual_state.pos.y;
        transform.translation.z = PLAYER_SPRITE_Z;
        sprite.flip_x = **flip;

        debug_timer.1 = visual_state.pos.x;
        debug_timer.2 = visual_state.pos.y;

        if !**moving {
            visual_state.walk_animation.reset();
            if let Some(atlas) = sprite.texture_atlas.as_mut() {
                atlas.index = 0;
            }
            continue;
        }

        visual_state.walk_animation.tick(time.delta());
        if visual_state.walk_animation.just_finished()
            && let Some(atlas) = sprite.texture_atlas.as_mut()
        {
            atlas.index = (atlas.index + 1) % 5;
        }
    }

    // One-shot diagnostic: does the replicated position actually change?
    let secs = time.elapsed_secs() as u32;
    if secs != debug_timer.0 {
        debug_timer.0 = secs;
        if secs.is_multiple_of(5) {
            debug!(
                "client: visual pos ({:.1}, {:.1})",
                debug_timer.1, debug_timer.2
            );
        }
    }
}

/// Follow the player this client controls (or any player until `Welcome`).
fn follow_camera(
    slot: Res<LocalSlot>,
    players: Query<&PlayerSlot>,
    sprites: Query<(&PlayerVisual, &Transform)>,
    visuals: Res<Visuals>,
    mut camera: Single<&mut Transform, (With<Camera2d>, Without<PlayerVisual>)>,
    time: Res<Time>,
) {
    let mut fallback: Option<Vec2> = None;
    let mut own: Option<Vec2> = None;

    for (&player, &visual) in visuals.0.iter() {
        let Ok((visual_state, _)) = sprites.get(visual) else {
            continue;
        };
        if fallback.is_none() {
            fallback = Some(visual_state.pos);
        }
        if let Ok(player_slot) = players.get(player)
            && slot.0.is_some_and(|mine| **player_slot == mine)
        {
            own = Some(visual_state.pos);
        }
    }

    let Some(focus) = own.or(fallback) else {
        return;
    };

    let focus = focus + Vec2::new(0.0, 8.0);
    let smoothing = 1.0 - (-6.0 * time.delta_secs()).exp();

    camera.translation.x = camera.translation.x.lerp(focus.x, smoothing);
    camera.translation.y = camera.translation.y.lerp(focus.y, smoothing);
}

#[cfg(feature = "dev")]
fn auto_screenshot(mut commands: Commands, time: Res<Time>, mut taken: Local<bool>) {
    if *taken || time.elapsed_secs() < 3.0 {
        return;
    }

    *taken = true;
    commands
        .spawn(Screenshot::primary_window())
        .observe(save_to_disk(SCREENSHOT_PATH));
}
