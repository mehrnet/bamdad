//! Route map geometry for the Inspector.
//!
//! Two projections are generated for every route:
//!
//! * an orthographic globe centered on the route, clipped to the visible
//!   hemisphere, for routes that fit at a glance; and
//! * a flat, north-up world map centered on the route's mean longitude, with a
//!   view box zoomed to the route, for routes that span too much of the globe.
//!
//! Slint renders the geometry as native `Path` commands. The view box is part
//! of the data, so the UI can animate a zoom between route changes without
//! regenerating geometry on every frame.

use serde::Deserialize;
use std::sync::OnceLock;

const SIZE: f32 = 640.0;
const CENTER: f32 = SIZE / 2.0;
const RADIUS: f32 = 300.0;
const MAP_SCALE: f32 = SIZE / 180.0;
const MAP_ASPECT: f32 = 1.4;
const DEG: f32 = std::f32::consts::PI / 180.0;

#[derive(Deserialize)]
struct Country {
    #[allow(dead_code)]
    c: String,
    r: Vec<Vec<[f32; 2]>>,
}

static COUNTRIES: OnceLock<Vec<Country>> = OnceLock::new();

fn countries() -> &'static [Country] {
    COUNTRIES.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/world-polygons.json")).unwrap_or_default()
    })
}

#[derive(Clone, Copy)]
pub struct ViewBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone)]
pub struct RouteLayer {
    pub ocean: String,
    pub land: String,
    pub coast: String,
    pub grid: String,
    pub route: String,
    /// Absolute coordinates in the 640 x 640 projection space.
    pub user: (f32, f32),
    pub endpoint: (f32, f32),
    pub outbound: Option<(f32, f32)>,
    pub view: ViewBox,
}

#[derive(Clone)]
pub struct RouteLayers {
    pub globe: RouteLayer,
    pub map: RouteLayer,
    pub map_mode: bool,
}

#[derive(Clone, Copy)]
struct Projected {
    x: f32,
    y: f32,
    z: f32,
}

fn project(lat: f32, lon: f32, center_lat: f32, center_lon: f32) -> Projected {
    let phi = lat * DEG;
    let lambda = (lon - center_lon) * DEG;
    let phi0 = center_lat * DEG;
    let (sin_phi, cos_phi) = phi.sin_cos();
    let (sin_phi0, cos_phi0) = phi0.sin_cos();
    let cos_lambda = lambda.cos();
    let z = sin_phi0 * sin_phi + cos_phi0 * cos_phi * cos_lambda;
    let x = cos_phi * lambda.sin();
    let y = cos_phi0 * sin_phi - sin_phi0 * cos_phi * cos_lambda;
    Projected {
        x: CENTER + RADIUS * x,
        y: CENTER - RADIUS * y,
        z,
    }
}

fn project_map(lat: f32, lon: f32, center_lon: f32) -> Projected {
    Projected {
        x: CENTER + wrap180(lon - center_lon) * MAP_SCALE,
        y: (90.0 - lat) * MAP_SCALE,
        z: 1.0,
    }
}

fn wrap180(value: f32) -> f32 {
    let mut value = value % 360.0;
    if value > 180.0 {
        value -= 360.0;
    } else if value < -180.0 {
        value += 360.0;
    }
    value
}

fn to_vec(lat: f32, lon: f32) -> (f32, f32, f32) {
    let phi = lat * DEG;
    let lambda = lon * DEG;
    let (sin_phi, cos_phi) = phi.sin_cos();
    (cos_phi * lambda.cos(), cos_phi * lambda.sin(), sin_phi)
}

fn to_lat_lon(v: (f32, f32, f32)) -> (f32, f32) {
    let lat = v.2.clamp(-1.0, 1.0).asin() / DEG;
    let lon = v.1.atan2(v.0) / DEG;
    (lat, lon)
}

fn dot(a: (f32, f32, f32), b: (f32, f32, f32)) -> f32 {
    a.0 * b.0 + a.1 * b.1 + a.2 * b.2
}

fn slerp(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    let dot = dot(a, b).clamp(-1.0, 1.0);
    let omega = dot.acos();
    if omega < 0.0001 {
        return a;
    }
    let sin_omega = omega.sin();
    let left = ((1.0 - t) * omega).sin() / sin_omega;
    let right = (t * omega).sin() / sin_omega;
    (
        a.0 * left + b.0 * right,
        a.1 * left + b.1 * right,
        a.2 * left + b.2 * right,
    )
}

/// Center of the route on the sphere.
fn center(points: &[(f32, f32)]) -> (f32, f32) {
    let mut sum = (0.0_f32, 0.0_f32, 0.0_f32);
    for &(lat, lon) in points {
        let v = to_vec(lat, lon);
        sum.0 += v.0;
        sum.1 += v.1;
        sum.2 += v.2;
    }
    let length = (sum.0 * sum.0 + sum.1 * sum.1 + sum.2 * sum.2).sqrt();
    if length < 0.001 {
        return (20.0, 10.0);
    }
    to_lat_lon((sum.0 / length, sum.1 / length, sum.2 / length))
}

fn circular_mean_lon(points: &[(f32, f32)]) -> f32 {
    let mut sin = 0.0_f32;
    let mut cos = 0.0_f32;
    for &(_, lon) in points {
        let radians = lon.to_radians();
        sin += radians.sin();
        cos += radians.cos();
    }
    if sin.abs() < 1e-5 && cos.abs() < 1e-5 {
        points.first().map(|point| point.1).unwrap_or(0.0)
    } else {
        sin.atan2(cos).to_degrees()
    }
}

fn max_pairwise_angle(points: &[(f32, f32)]) -> f32 {
    let vectors: Vec<_> = points
        .iter()
        .map(|&(lat, lon)| to_vec(lat, lon))
        .collect();
    let mut max = 0.0_f32;
    for left in 0..vectors.len() {
        for right in (left + 1)..vectors.len() {
            max = max.max(dot(vectors[left], vectors[right]).clamp(-1.0, 1.0).acos().to_degrees());
        }
    }
    max
}

/// Bisect along the great circle until the point reaches the limb.
fn limb_crossing(
    a: (f32, f32, f32),
    b: (f32, f32, f32),
    view: (f32, f32, f32),
) -> (f32, f32, f32) {
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        let point = slerp(a, b, mid);
        if dot(point, view) >= 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    slerp(a, b, 0.5 * (lo + hi))
}

fn visible_ring(
    ring: &[[f32; 2]],
    view: (f32, f32, f32),
    center_lat: f32,
    center_lon: f32,
) -> Vec<Projected> {
    let vertices: Vec<(f32, f32, f32)> = ring
        .iter()
        .map(|point| to_vec(point[1], point[0]))
        .collect();
    if vertices.len() < 3 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for index in 0..vertices.len() {
        let a = vertices[index];
        let b = vertices[(index + 1) % vertices.len()];
        let a_visible = dot(a, view) >= 0.0;
        let b_visible = dot(b, view) >= 0.0;
        if a_visible {
            let (lat, lon) = to_lat_lon(a);
            out.push(project(lat, lon, center_lat, center_lon));
        }
        if a_visible != b_visible {
            let crossing = if a_visible {
                limb_crossing(a, b, view)
            } else {
                limb_crossing(b, a, view)
            };
            let (lat, lon) = to_lat_lon(crossing);
            out.push(project(lat, lon, center_lat, center_lon));
        }
    }
    out
}

fn map_ring(ring: &[[f32; 2]], center_lon: f32) -> Vec<Projected> {
    let mut out = Vec::with_capacity(ring.len());
    let mut previous: Option<f32> = None;
    for point in ring {
        let lon = match previous {
            Some(previous) => previous + wrap180(point[0] - previous),
            None => point[0],
        };
        previous = Some(lon);
        out.push(Projected {
            x: CENTER + (lon - center_lon) * MAP_SCALE,
            y: (90.0 - point[1]) * MAP_SCALE,
            z: 1.0,
        });
    }
    out
}

fn write_ring(points: &[Projected], land: &mut String, coast: &mut String) {
    if points.len() < 3 {
        return;
    }
    let mut commands = String::new();
    for (index, point) in points.iter().enumerate() {
        if index == 0 {
            commands.push_str(&format!("M {:.1} {:.1}", point.x, point.y));
        } else {
            commands.push_str(&format!(" L {:.1} {:.1}", point.x, point.y));
        }
    }
    coast.push_str(&commands);
    coast.push(' ');
    land.push_str(&commands);
    land.push_str(" Z ");
}

fn globe_geometry(center_lat: f32, center_lon: f32) -> (String, String, String) {
    let view = to_vec(center_lat, center_lon);
    let mut land = String::new();
    let mut coast = String::new();
    for country in countries() {
        for ring in &country.r {
            let projected = visible_ring(ring, view, center_lat, center_lon);
            write_ring(&projected, &mut land, &mut coast);
        }
    }

    let mut grid = String::new();
    for lat in [-60.0_f32, -30.0, 0.0, 30.0, 60.0] {
        let mut segment = String::new();
        let mut lon = -180.0;
        while lon <= 180.0 {
            let p = project(lat, lon, center_lat, center_lon);
            if p.z >= 0.0 {
                if segment.is_empty() {
                    segment.push_str(&format!("M {:.1} {:.1}", p.x, p.y));
                } else {
                    segment.push_str(&format!(" L {:.1} {:.1}", p.x, p.y));
                }
            } else {
                grid.push_str(&segment);
                segment.clear();
            }
            lon += 4.0;
        }
        grid.push_str(&segment);
    }
    for lon in (-180..180).step_by(30) {
        let mut segment = String::new();
        let mut lat = -80.0;
        while lat <= 80.0 {
            let p = project(lat, lon as f32, center_lat, center_lon);
            if p.z >= 0.0 {
                if segment.is_empty() {
                    segment.push_str(&format!("M {:.1} {:.1}", p.x, p.y));
                } else {
                    segment.push_str(&format!(" L {:.1} {:.1}", p.x, p.y));
                }
            } else {
                grid.push_str(&segment);
                segment.clear();
            }
            lat += 4.0;
        }
        grid.push_str(&segment);
    }

    (land, coast, grid)
}

/// Lift the middle of a route segment away from the equator so the line reads
/// as a great-circle arc rather than a straight chord.
fn apply_bow(samples: &mut [(f32, f32)], mid_lat: f32, factor: f32) {
    if samples.len() < 3 {
        return;
    }
    let (x0, y0) = samples[0];
    let (x1, y1) = samples[samples.len() - 1];
    let dx = x1 - x0;
    let dy = y1 - y0;
    let length = (dx * dx + dy * dy).sqrt();
    if length < 1.0 {
        return;
    }
    let mut px = -dy / length;
    let mut py = dx / length;
    if mid_lat >= 0.0 {
        if py > 0.0 {
            px = -px;
            py = -py;
        }
    } else if py < 0.0 {
        px = -px;
        py = -py;
    }
    let bow = length * factor;
    let last = (samples.len() - 1) as f32;
    for (index, sample) in samples.iter_mut().enumerate() {
        let t = index as f32 / last;
        let amount = bow * (std::f32::consts::PI * t).sin();
        sample.0 += px * amount;
        sample.1 += py * amount;
    }
}

fn globe_route(points: &[(f32, f32)], center_lat: f32, center_lon: f32) -> String {
    let mut path = String::new();
    for pair in points.windows(2) {
        let a = to_vec(pair[0].0, pair[0].1);
        let b = to_vec(pair[1].0, pair[1].1);
        let mut samples = Vec::new();
        let mut visible = true;
        for step in 0..=36 {
            let t = step as f32 / 36.0;
            let (lat, lon) = to_lat_lon(slerp(a, b, t));
            let p = project(lat, lon, center_lat, center_lon);
            if p.z < 0.0 {
                visible = false;
                break;
            }
            samples.push((p.x, p.y));
        }
        if visible && samples.len() >= 2 {
            let mid_lat = (pair[0].0 + pair[1].0) / 2.0;
            apply_bow(&mut samples, mid_lat, 0.10);
            for (index, (x, y)) in samples.iter().enumerate() {
                if index == 0 {
                    path.push_str(&format!("M {x:.1} {y:.1}"));
                } else {
                    path.push_str(&format!(" L {x:.1} {y:.1}"));
                }
            }
        }
    }
    path
}

fn map_geometry(center_lon: f32, view: ViewBox) -> (String, String) {
    let pad = 140.0;
    let min_x = view.x - pad;
    let max_x = view.x + view.width + pad;
    let min_y = view.y - pad;
    let max_y = view.y + view.height + pad;
    let mut land = String::new();
    let mut coast = String::new();
    for country in countries() {
        for ring in &country.r {
            let projected = map_ring(ring, center_lon);
            if projected.len() < 3 {
                continue;
            }
            let mut ring_min_x = f32::INFINITY;
            let mut ring_max_x = f32::NEG_INFINITY;
            let mut ring_min_y = f32::INFINITY;
            let mut ring_max_y = f32::NEG_INFINITY;
            for point in &projected {
                ring_min_x = ring_min_x.min(point.x);
                ring_max_x = ring_max_x.max(point.x);
                ring_min_y = ring_min_y.min(point.y);
                ring_max_y = ring_max_y.max(point.y);
            }
            if ring_max_x < min_x
                || ring_min_x > max_x
                || ring_max_y < min_y
                || ring_min_y > max_y
            {
                continue;
            }
            write_ring(&projected, &mut land, &mut coast);
        }
    }
    (land, coast)
}

fn map_grid() -> String {
    let mut grid = String::new();
    let world_left = CENTER - 180.0 * MAP_SCALE;
    let world_right = CENTER + 180.0 * MAP_SCALE;
    for lat in [-60.0_f32, -30.0, 0.0, 30.0, 60.0] {
        let y = (90.0 - lat) * MAP_SCALE;
        grid.push_str(&format!(
            "M {world_left:.1} {y:.1} L {world_right:.1} {y:.1} "
        ));
    }
    let mut offset = -180.0;
    while offset <= 180.0 {
        let x = CENTER + offset * MAP_SCALE;
        let top = (90.0 - 85.0) * MAP_SCALE;
        let bottom = (90.0 + 85.0) * MAP_SCALE;
        grid.push_str(&format!("M {x:.1} {top:.1} L {x:.1} {bottom:.1} "));
        offset += 30.0;
    }
    grid
}

fn map_route(points: &[(f32, f32)], center_lon: f32) -> (String, Vec<(f32, f32)>) {
    let mut path = String::new();
    let mut samples = Vec::new();
    let mut previous_x: Option<f32> = None;
    for pair in points.windows(2) {
        let a = to_vec(pair[0].0, pair[0].1);
        let b = to_vec(pair[1].0, pair[1].1);
        let mut segment = Vec::new();
        for step in 0..=36 {
            let t = step as f32 / 36.0;
            let (lat, lon) = to_lat_lon(slerp(a, b, t));
            let mut x = CENTER + (lon - center_lon) * MAP_SCALE;
            if let Some(previous) = previous_x {
                while x - previous > SIZE {
                    x -= SIZE * 2.0;
                }
                while x - previous < -SIZE {
                    x += SIZE * 2.0;
                }
            }
            previous_x = Some(x);
            segment.push((x, (90.0 - lat) * MAP_SCALE));
        }
        let mid_lat = (pair[0].0 + pair[1].0) / 2.0;
        apply_bow(&mut segment, mid_lat, 0.05);
        for (index, (x, y)) in segment.iter().enumerate() {
            if index == 0 {
                path.push_str(&format!("M {x:.1} {y:.1}"));
            } else {
                path.push_str(&format!(" L {x:.1} {y:.1}"));
            }
            samples.push((*x, *y));
        }
    }
    (path, samples)
}

fn fit_globe_view(points: &[(f32, f32)]) -> ViewBox {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in points {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if !min_x.is_finite() {
        return ViewBox {
            x: 0.0,
            y: 0.0,
            width: SIZE,
            height: SIZE,
        };
    }
    let center_x = (min_x + max_x) / 2.0;
    let center_y = (min_y + max_y) / 2.0;
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    let height = (span_y * 2.1).max(250.0);
    let mut width = height * MAP_ASPECT;
    if width < span_x * 1.6 {
        width = span_x * 1.6;
    }
    width = width.min(SIZE);
    let height = width / MAP_ASPECT;
    ViewBox {
        x: (center_x - width / 2.0).clamp(0.0, (SIZE - width).max(0.0)),
        y: (center_y - height / 2.0).clamp(0.0, (SIZE - height).max(0.0)),
        width,
        height,
    }
}

fn fit_map_view(points: &[(f32, f32)]) -> ViewBox {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in points {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if !min_x.is_finite() {
        return ViewBox {
            x: CENTER - 460.0,
            y: CENTER - 270.0,
            width: 920.0,
            height: 540.0,
        };
    }
    let center_x = (min_x + max_x) / 2.0;
    let route_y = (min_y + max_y) / 2.0;
    let span_x = (max_x - min_x).max(1.0);
    let span_y = (max_y - min_y).max(1.0);
    // Bias the vertical center toward the equator so the route has context
    // without showing the entire world.
    let center_y = (route_y + CENTER) / 2.0;
    let height = (span_y * 1.6).max(380.0);
    let mut width = height * MAP_ASPECT;
    if width < span_x * 1.3 {
        width = span_x * 1.3;
    }
    width = width.min(1000.0);
    let height = width / MAP_ASPECT;
    ViewBox {
        x: center_x - width / 2.0,
        y: center_y - height / 2.0,
        width,
        height,
    }
}

fn circle_path(cx: f32, cy: f32, radius: f32) -> String {
    let steps = 128;
    let mut path = String::new();
    for step in 0..=steps {
        let angle = step as f32 / steps as f32 * std::f32::consts::TAU;
        let x = cx + radius * angle.cos();
        let y = cy + radius * angle.sin();
        if step == 0 {
            path.push_str(&format!("M {x:.1} {y:.1}"));
        } else {
            path.push_str(&format!(" L {x:.1} {y:.1}"));
        }
    }
    path.push_str(" Z");
    path
}

pub fn route_layers(
    user: (f32, f32),
    endpoint: (f32, f32),
    outbound: Option<(f32, f32)>,
) -> RouteLayers {
    let mut points = vec![user, endpoint];
    if let Some(outbound) = outbound {
        points.push(outbound);
    }
    let (globe_lat, globe_lon) = center(&points);
    let map_lon = circular_mean_lon(&points);

    let (land, coast, grid) = globe_geometry(globe_lat, globe_lon);
    let route = globe_route(&points, globe_lat, globe_lon);
    let globe_user = project(user.0, user.1, globe_lat, globe_lon);
    let globe_endpoint = project(endpoint.0, endpoint.1, globe_lat, globe_lon);
    let globe_outbound = outbound.map(|point| project(point.0, point.1, globe_lat, globe_lon));
    let mut globe_points = vec![(globe_user.x, globe_user.y), (globe_endpoint.x, globe_endpoint.y)];
    if let Some(point) = globe_outbound {
        globe_points.push((point.x, point.y));
    }
    let globe_view = fit_globe_view(&globe_points);

    let (map_route, map_samples) = map_route(&points, map_lon);
    let map_user = project_map(user.0, user.1, map_lon);
    let map_endpoint = project_map(endpoint.0, endpoint.1, map_lon);
    let map_outbound = outbound.map(|point| project_map(point.0, point.1, map_lon));
    let mut map_points = map_samples;
    map_points.push((map_user.x, map_user.y));
    map_points.push((map_endpoint.x, map_endpoint.y));
    if let Some(point) = map_outbound {
        map_points.push((point.x, point.y));
    }
    let map_view = fit_map_view(&map_points);
    let (map_land, map_coast) = map_geometry(map_lon, map_view);

    let far_side = points.iter().any(|&(lat, lon)| {
        project(lat, lon, globe_lat, globe_lon).z < 0.0
    });
    let map_mode = far_side || max_pairwise_angle(&points) > 85.0;

    RouteLayers {
        globe: RouteLayer {
            ocean: circle_path(CENTER, CENTER, RADIUS),
            land,
            coast,
            grid,
            route,
            user: (globe_user.x, globe_user.y),
            endpoint: (globe_endpoint.x, globe_endpoint.y),
            outbound: globe_outbound.map(|point| (point.x, point.y)),
            view: globe_view,
        },
        map: RouteLayer {
            ocean: String::new(),
            land: map_land,
            coast: map_coast,
            grid: map_grid(),
            route: map_route,
            user: (map_user.x, map_user.y),
            endpoint: (map_endpoint.x, map_endpoint.y),
            outbound: map_outbound.map(|point| (point.x, point.y)),
            view: map_view,
        },
        map_mode,
    }
}

pub fn idle_layers() -> RouteLayers {
    static IDLE: OnceLock<RouteLayers> = OnceLock::new();
    IDLE.get_or_init(|| {
        let (land, coast, grid) = globe_geometry(20.0, 10.0);
        let full = ViewBox {
            x: 0.0,
            y: 0.0,
            width: SIZE,
            height: SIZE,
        };
        let empty_map = RouteLayer {
            ocean: String::new(),
            land: String::new(),
            coast: String::new(),
            grid: String::new(),
            route: String::new(),
            user: (CENTER, CENTER),
            endpoint: (CENTER, CENTER),
            outbound: None,
            view: full,
        };
        RouteLayers {
            globe: RouteLayer {
                ocean: circle_path(CENTER, CENTER, RADIUS),
                land,
                coast,
                grid,
                route: String::new(),
                user: (CENTER, CENTER),
                endpoint: (CENTER, CENTER),
                outbound: None,
                view: full,
            },
            map: empty_map,
            map_mode: false,
        }
    })
    .clone()
}
