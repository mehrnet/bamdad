//! Orthographic globe renderer for the Inspector route map.
//!
//! Country outlines come from a compact Natural Earth 1:50m dataset. The globe
//! is re-rendered as SVG whenever the route center changes; Slint rasterizes
//! the SVG and draws the route points on top.

use serde::Deserialize;
use std::sync::OnceLock;

const SIZE: f32 = 640.0;
const CENTER: f32 = SIZE / 2.0;
const RADIUS: f32 = 300.0;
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

fn slerp(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    let dot = (a.0 * b.0 + a.1 * b.1 + a.2 * b.2).clamp(-1.0, 1.0);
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
pub fn center(points: &[(f32, f32)]) -> (f32, f32) {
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

/// Normalized (0..1) screen position of a point, or None when it is on the
/// far side of the globe.
pub fn normalized(lat: f32, lon: f32, center_lat: f32, center_lon: f32) -> Option<(f32, f32)> {
    let p = project(lat, lon, center_lat, center_lon);
    if p.z < 0.0 {
        return None;
    }
    Some((p.x / SIZE, p.y / SIZE))
}

/// A great-circle route path in the globe's 640x640 view box.
pub fn route_path(points: &[(f32, f32)], center_lat: f32, center_lon: f32) -> String {
    let mut path = String::new();
    for pair in points.windows(2) {
        let (a_lat, a_lon) = pair[0];
        let (b_lat, b_lon) = pair[1];
        let a = to_vec(a_lat, a_lon);
        let b = to_vec(b_lat, b_lon);
        let mut segment = String::new();
        let mut visible = true;
        for step in 0..=36 {
            let t = step as f32 / 36.0;
            let (lat, lon) = to_lat_lon(slerp(a, b, t));
            let p = project(lat, lon, center_lat, center_lon);
            if p.z < 0.0 {
                visible = false;
                break;
            }
            if segment.is_empty() {
                segment.push_str(&format!("M {:.1} {:.1}", p.x, p.y));
            } else {
                segment.push_str(&format!(" L {:.1} {:.1}", p.x, p.y));
            }
        }
        if visible {
            path.push_str(&segment);
        }
    }
    path
}

fn append_segments(points: &[Projected], path: &mut String, close: bool) {
    let mut segment = String::new();
    for p in points {
        if p.z >= 0.0 {
            if segment.is_empty() {
                segment.push_str(&format!("M {:.1} {:.1}", p.x, p.y));
            } else {
                segment.push_str(&format!(" L {:.1} {:.1}", p.x, p.y));
            }
        } else {
            if close && !segment.is_empty() {
                segment.push_str(" Z");
            }
            path.push_str(&segment);
            segment.clear();
        }
    }
    if close && !segment.is_empty() {
        segment.push_str(" Z");
    }
    path.push_str(&segment);
}

pub fn render(center_lat: f32, center_lon: f32) -> String {
    let mut land = String::new();
    let mut coast = String::new();
    for country in countries() {
        for ring in &country.r {
            let projected: Vec<Projected> = ring
                .iter()
                .map(|point| project(point[1], point[0], center_lat, center_lon))
                .collect();
            if projected.len() < 3 {
                continue;
            }
            let all_visible = projected.iter().all(|point| point.z >= 0.0);
            if all_visible {
                append_segments(&projected, &mut land, true);
            } else {
                append_segments(&projected, &mut coast, false);
            }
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

    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="640" viewBox="0 0 640 640">
  <defs>
    <radialGradient id="ocean" cx="35%" cy="28%" r="78%">
      <stop offset="0%" stop-color="#1b3044"/>
      <stop offset="60%" stop-color="#0c1a27"/>
      <stop offset="100%" stop-color="#04080d"/>
    </radialGradient>
    <radialGradient id="shade" cx="48%" cy="42%" r="62%">
      <stop offset="55%" stop-color="#000000" stop-opacity="0"/>
      <stop offset="100%" stop-color="#000000" stop-opacity="0.55"/>
    </radialGradient>
    <clipPath id="globe"><circle cx="320" cy="320" r="300"/></clipPath>
  </defs>
  <circle cx="320" cy="320" r="300" fill="url(#ocean)" stroke="#36506a" stroke-width="1.6"/>
  <g clip-path="url(#globe)">
    <path d="{grid}" fill="none" stroke="#38546e" stroke-width="0.6" stroke-opacity="0.55"/>
    <path d="{land}" fill="#a7bccf" fill-opacity="0.20" fill-rule="evenodd" stroke="#dbe7f3" stroke-opacity="0.30" stroke-width="0.55"/>
    <path d="{coast}" fill="none" stroke="#dbe7f3" stroke-opacity="0.35" stroke-width="0.55"/>
  </g>
  <circle cx="320" cy="320" r="300" fill="url(#shade)" pointer-events="none"/>
  <circle cx="320" cy="320" r="300" fill="none" stroke="#45617c" stroke-width="1.4"/>
</svg>"#
    )
}
