//! Client: renders the Tiled map and replicated players, sends local input to
//! the authoritative server. All movement happens server-side.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use bevy::{
    asset::AssetPlugin,
    camera::ScalingMode,
    prelude::*,
    render::view::screenshot::{Screenshot, save_to_disk},
    sprite::Anchor,
    text::FontSize,
    window::WindowResolution,
};
use bevy_ecs_tiled::prelude::*;
use lightyear::prelude::{client::*, *};
use shared::{
    InputState, MainChannel, PLAYER_SPRITE_Z, PlayerFlip, PlayerMoving, PlayerPosition, PlayerSlot,
    SERVER_ADDR, SharedPlugin, TICK_HZ, Welcome,
};
use thiserror::Error;

const PLAYER_TEXTURE: &str = "isometrictilemap/IsoCharacter.png";
const CAMERA_VIEW_HEIGHT: f32 = 160.0;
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

/// Everything that can go wrong before the app even starts.
#[derive(Debug, Error)]
enum ClientError {
    #[error("failed to locate the workspace assets directory")]
    AssetsNotFound(#[from] std::io::Error),
}

fn main() -> Result<(), ClientError> {
    info!("client: starting (server is {SERVER_ADDR})");
    // Assets live at the workspace root, next to the client crate.
    let assets_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("assets")
        .canonicalize()?;
    let mut app = App::new();

    app.add_plugins(
        DefaultPlugins
            .set(AssetPlugin {
                file_path: assets_path.to_string_lossy().into_owned(),
                ..default()
            })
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
            update_player_visuals,
            follow_camera,
        )
            .chain(),
    )
    .add_systems(Update, close_on_esc);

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

fn close_on_esc(keys: Res<ButtonInput<KeyCode>>, mut exit: MessageWriter<AppExit>) {
    if keys.just_pressed(KeyCode::Escape) {
        exit.write(AppExit::Success);
    }
}

fn auto_screenshot(mut commands: Commands, time: Res<Time>, mut taken: Local<bool>) {
    if *taken || time.elapsed_secs() < 3.0 {
        return;
    }

    *taken = true;
    commands
        .spawn(Screenshot::primary_window())
        .observe(save_to_disk(SCREENSHOT_PATH));
}
