# Generated map assets

- `world-map.svg` is generated from Natural Earth 1:110m admin-0 countries
  (public domain), projected equirectangular and cropped to latitude -60..70.
- `crates/bamdad-app/src/country_coords.rs` uses Natural Earth 1:110m
  populated places (admin-0 capitals) and country label points (public
  domain) for the fixed capital fallback.

Regenerate both from the Natural Earth GeoJSON sources when updating the map.
