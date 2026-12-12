use bevy::{
    camera::ScalingMode,
    prelude::*,
    render::view::screenshot::{Screenshot, save_to_disk},
    sprite::Anchor,
    text::FontSize,
    window::WindowResolution,
};
use bevy_ecs_tiled::prelude::*;

const MAP_PATH: &str = "maps/test.tmx";
const PLAYER_TEXTURE: &str = "isometrictilemap/IsoCharacter.png";
const MAP_ANCHOR: TilemapAnchor = TilemapAnchor::Center;
const PLAYER_SPEED: f32 = 80.0;
const PLAYER_SPRITE_Z: f32 = 20.0;
const SPAWN_TILE: (u32, u32) = (8, 8);
const CAMERA_VIEW_HEIGHT: f32 = 160.0;
const SCREENSHOT_PATH: &str = "screenshot.png";

/// Walkability and geometry of the currently loaded Tiled map.
#[derive(Resource)]
struct IsoMap {
    size: TilemapSize,
    grid: TilemapGridSize,
    tile_size: TilemapTileSize,
    map_type: TilemapType,
    /// Indexed as `tiled_y * width + tiled_x`, in Tiled coordinates (y grows downwards).
    walkable: Vec<bool>,
}

impl IsoMap {
    fn is_walkable(&self, world: Vec2) -> bool {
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

#[derive(Component)]
struct Player {
    walk_animation: Timer,
}

fn main() {
    let mut app = App::new();

    app.add_plugins(
        DefaultPlugins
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
    .add_observer(on_map_created)
    .add_systems(Startup, setup)
    .add_systems(Update, (update_player, follow_camera).chain())
    .add_systems(Update, close_on_esc);

    if std::env::var_os("BEVY_SHOT").is_some() {
        app.add_systems(Update, auto_screenshot);
    }

    app.run();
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
        TiledMap(asset_server.load(MAP_PATH)),
        MAP_ANCHOR,
        // Isometric maps need per-row chunks so tall tiles are sorted correctly.
        TilemapRenderSettings {
            render_chunk_size: UVec2::new(64, 1),
            y_sort: true,
        },
    ));
}

fn on_map_created(
    map_created: On<TiledEvent<MapCreated>>,
    maps: Res<Assets<TiledMapAsset>>,
    asset_server: Res<AssetServer>,
    mut atlas_layouts: ResMut<Assets<TextureAtlasLayout>>,
    mut commands: Commands,
    players: Query<(), With<Player>>,
) {
    let Some(map) = map_created.map_asset(&maps) else {
        return;
    };

    let walkable = build_walkable_grid(map);

    // bevy_ecs_tilemap uses y-up tile coordinates, Tiled data is y-down.
    let spawn_tile = TilePos::new(SPAWN_TILE.0, map.tilemap_size.y - 1 - SPAWN_TILE.1);
    let spawn = spawn_tile.center_in_world(
        &map.tilemap_size,
        &map.grid_size,
        &map.largest_tile_size,
        &map.map_type,
        &MAP_ANCHOR,
    );

    let iso_map = IsoMap {
        size: map.tilemap_size,
        grid: map.grid_size,
        tile_size: map.largest_tile_size,
        map_type: map.map_type,
        walkable,
    };

    info!(
        "Map loaded: {:?}, spawn at {spawn} (walkable: {})",
        map.tilemap_size,
        iso_map.is_walkable(spawn)
    );

    commands.insert_resource(iso_map);

    // Keep the player alive across map reloads.
    if !players.is_empty() {
        return;
    }

    let layout = atlas_layouts.add(TextureAtlasLayout::from_grid(
        UVec2::splat(32),
        5,
        4,
        None,
        None,
    ));

    commands.spawn((
        Player {
            walk_animation: Timer::from_seconds(0.1, TimerMode::Repeating),
        },
        Sprite::from_atlas_image(
            asset_server.load(PLAYER_TEXTURE),
            TextureAtlas { layout, index: 0 },
        ),
        // Feet are ~10px below the sprite center in the 32x32 frame.
        Anchor(Vec2::new(0.0, -0.32)),
        Transform::from_xyz(spawn.x, spawn.y, PLAYER_SPRITE_Z),
    ));
}

fn build_walkable_grid(map: &TiledMapAsset) -> Vec<bool> {
    let size = map.tilemap_size;
    let mut walkable = vec![false; (size.x * size.y) as usize];

    for layer in map.map.layers() {
        if layer.name != "ground" {
            continue;
        }

        let Some(tiles) = layer.as_tile_layer() else {
            continue;
        };

        for y in 0..size.y as i32 {
            for x in 0..size.x as i32 {
                // In this map, tilesets ids >= 88 are water tiles.
                let is_walkable = tiles.get_tile(x, y).is_some_and(|tile| tile.id() < 88);
                walkable[(y * size.x as i32 + x) as usize] = is_walkable;
            }
        }
    }

    walkable
}

fn update_player(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    map: Option<Res<IsoMap>>,
    player: Single<(&mut Transform, &mut Sprite, &mut Player)>,
) {
    let (mut transform, mut sprite, mut animation) = player.into_inner();

    let mut direction = Vec2::ZERO;
    if keys.any_pressed([
        KeyCode::KeyW,
        KeyCode::ArrowUp,
        KeyCode::Numpad8,
        KeyCode::Numpad7,
        KeyCode::Numpad9,
    ]) {
        direction.y += 1.0;
    }
    if keys.any_pressed([
        KeyCode::KeyS,
        KeyCode::ArrowDown,
        KeyCode::Numpad2,
        KeyCode::Numpad1,
        KeyCode::Numpad3,
    ]) {
        direction.y -= 1.0;
    }
    if keys.any_pressed([
        KeyCode::KeyA,
        KeyCode::ArrowLeft,
        KeyCode::Numpad4,
        KeyCode::Numpad7,
        KeyCode::Numpad1,
    ]) {
        direction.x -= 1.0;
    }
    if keys.any_pressed([
        KeyCode::KeyD,
        KeyCode::ArrowRight,
        KeyCode::Numpad6,
        KeyCode::Numpad9,
        KeyCode::Numpad3,
    ]) {
        direction.x += 1.0;
    }

    let moving = direction != Vec2::ZERO;
    if !moving {
        animation.walk_animation.reset();
        if let Some(atlas) = sprite.texture_atlas.as_mut() {
            atlas.index = 0;
        }
        return;
    }

    direction = direction.normalize();
    let step = direction * PLAYER_SPEED * time.delta_secs();
    let current = transform.translation.truncate();

    if let Some(map) = map.as_ref() {
        let target = current + step;
        if map.is_walkable(target) {
            transform.translation.x = target.x;
            transform.translation.y = target.y;
        } else if map.is_walkable(current + Vec2::new(step.x, 0.0)) {
            transform.translation.x += step.x;
        } else if map.is_walkable(current + Vec2::new(0.0, step.y)) {
            transform.translation.y += step.y;
        }
    }

    if direction.x.abs() > 0.01 {
        sprite.flip_x = direction.x < 0.0;
    }

    animation.walk_animation.tick(time.delta());
    if animation.walk_animation.just_finished()
        && let Some(atlas) = sprite.texture_atlas.as_mut()
    {
        atlas.index = (atlas.index + 1) % 5;
    }
}

fn follow_camera(
    player: Single<&Transform, With<Player>>,
    mut camera: Single<&mut Transform, (With<Camera2d>, Without<Player>)>,
    time: Res<Time>,
) {
    let focus = player.translation.truncate() + Vec2::new(0.0, 8.0);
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
