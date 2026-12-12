# Isometric prototype

Small Bevy 0.20 prototype: an isometric Tiled map with a walking character.

## Run

The game is the `client` package inside this Cargo workspace.

```bash
cargo run -p client
```

Run from the workspace root (or from `client/` with `cargo run`), because Bevy
resolves `client/assets/` relative to `CARGO_MANIFEST_DIR` in development.
Release builds look for `assets/` next to the executable.

## Controls

- `WASD` / arrow keys — walk (screen-space directions)
- `Esc` — quit

## Map

The map is `client/assets/maps/test.tmx`, the tileset is `client/assets/maps/test.tsx`.

- Orientation: isometric, tile size `32 x 16`
- Tileset: `32 x 32`, 11 columns, no margin/spacing
- Layers: `ground` (walkable tiles, water blocks movement) and `objects` (props)

Open `client/assets/maps/test.tmx` in [Tiled](https://www.mapeditor.org/) and edit it.
`bevy_ecs_tiled` reloads the map when the asset changes (debug builds).

## How it works

- `bevy_ecs_tiled` loads the Tiled map and renders it with `bevy_ecs_tilemap`.
- On `MapCreated` the game builds a walkability grid from the `ground` layer
  (tileset ids `>= 88` are water) and spawns the player at tile `(8, 8)`.
- Movement uses `TilePos::from_world_pos` for axis-separated collision, so the
  player stops at the water edge and slides along it.
- The camera is orthographic (`FixedVertical`, 160 world units) and smoothly
  follows the player.

## Dev helpers

- `BEVY_SHOT=1 cargo run -p client` saves `screenshot.png` in the working directory after
  three seconds. Useful for checking rendering without a desktop.

## Assets

See `client/assets/CREDITS.md`.
