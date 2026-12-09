# Generated map assets

- `crates/bamdad-app/assets/world-polygons.json` is generated from Natural
  Earth 1:50m admin-0 countries (public domain), simplified and compacted for
  the runtime orthographic globe renderer.
- `crates/bamdad-app/src/country_coords.rs` uses Natural Earth 1:110m
  populated places (admin-0 capitals) and country label points (public
  domain) for the fixed capital fallback.

Regenerate from the Natural Earth GeoJSON sources when updating the map.
