//! Geometry derived from geometry: `GEOHASH_ENCODE`, `GEOHASH_DECODE`,
//! `GEO_CENTROID`, `GEO_BBOX`, `GEO_LENGTH`, `GEO_BEARING`, `GEO_DESTINATION`,
//! `GEO_SIMPLIFY`.
//!
//! Same conventions as the rest of the module: a bare pair is `[lon, lat]`,
//! `{lat, lon}` objects and GeoJSON are accepted, a null argument gives
//! null, lengths are Haversine metres on a sphere of radius 6,371 km, and
//! the centroid is planar in lon/lat as containment is.

use super::{
    finite_number, geometry_arg, meters, parts, point_arg, valid_lat_lon, Geometry, Poly, Pt, Ring,
};
use crate::error::{DbError, DbResult};
use crate::storage::distance_meters;
use serde_json::{json, Value};

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "GEOHASH_ENCODE" => geohash_encode(args).map(Some),
        "GEOHASH_DECODE" => geohash_decode(args).map(Some),
        "GEO_CENTROID" => {
            let Some(g) = one_geometry(name, args)? else {
                return Ok(Some(Value::Null));
            };
            let (lon, lat) = centroid_of(&g);
            Ok(Some(json!({ "type": "Point", "coordinates": [lon, lat] })))
        }
        "GEO_BBOX" => {
            let Some(g) = one_geometry(name, args)? else {
                return Ok(Some(Value::Null));
            };
            let mut bbox = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            for (lon, lat) in parts(&g).points {
                bbox[0] = bbox[0].min(lon);
                bbox[1] = bbox[1].min(lat);
                bbox[2] = bbox[2].max(lon);
                bbox[3] = bbox[3].max(lat);
            }
            Ok(Some(json!(bbox)))
        }
        "GEO_LENGTH" => {
            let Some(g) = one_geometry(name, args)? else {
                return Ok(Some(Value::Null));
            };
            let parts = parts(&g);
            // Off the globe, as GEO_DISTANCE: null rather than a meaningless sum.
            if parts
                .points
                .iter()
                .any(|&(lon, lat)| !valid_lat_lon(lat, lon))
            {
                return Ok(Some(Value::Null));
            }
            // Folded from 0.0: the sum of no segment is -0.0.
            let length = parts
                .segments
                .iter()
                .fold(0.0, |sum, (a, b)| sum + distance_meters(a.1, a.0, b.1, b.0));
            Ok(Some(meters(length)))
        }
        "GEO_BEARING" => geo_bearing(args).map(Some),
        "GEO_BUFFER" => buffer(args).map(Some),
        "GEO_ROUTE_DISTANCE" => route(args).map(Some),
        "GEO_DESTINATION" => geo_destination(args).map(Some),
        "GEO_SIMPLIFY" => geo_simplify(args).map(Some),
        _ => super::h3::evaluate(name, args),
    }
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

/// The single geometry argument of `name`; `None` when it is null.
fn one_geometry(name: &str, args: &[Value]) -> DbResult<Option<Geometry>> {
    if args.len() != 1 {
        return Err(err(format!("{name} requires 1 argument: a geometry")));
    }
    if args[0].is_null() {
        return Ok(None);
    }
    geometry_arg(name, &args[0]).map(Some)
}

// ---------------------------------------------------------------------------
// Geohash
// ---------------------------------------------------------------------------

const BASE32: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";
/// Longest hash GEOHASH_ENCODE writes: 60 bits, a cell of a few centimetres.
const MAX_PRECISION: u64 = 12;
/// Longest hash GEOHASH_DECODE reads (a double holds no more).
const MAX_DECODED: usize = 20;

fn encode(lat: f64, lon: f64, precision: usize) -> String {
    let mut lat_range = (-90.0, 90.0);
    let mut lon_range = (-180.0, 180.0);
    let mut out = String::with_capacity(precision);
    let (mut even, mut bits, mut index) = (true, 0, 0usize);
    while out.len() < precision {
        let (value, range) = if even {
            (lon, &mut lon_range)
        } else {
            (lat, &mut lat_range)
        };
        let mid = (range.0 + range.1) / 2.0;
        index <<= 1;
        if value >= mid {
            index |= 1;
            range.0 = mid;
        } else {
            range.1 = mid;
        }
        even = !even;
        bits += 1;
        if bits == 5 {
            out.push(BASE32[index] as char);
            bits = 0;
            index = 0;
        }
    }
    out
}

/// `((lat_min, lat_max), (lon_min, lon_max))` of a hash's cell.
fn decode(hash: &str) -> Option<((f64, f64), (f64, f64))> {
    if hash.is_empty() || hash.len() > MAX_DECODED {
        return None;
    }
    let mut lat_range = (-90.0, 90.0);
    let mut lon_range = (-180.0, 180.0);
    let mut even = true;
    for c in hash.bytes() {
        let index = BASE32.iter().position(|b| *b == c.to_ascii_lowercase())?;
        for bit in (0..5).rev() {
            let range = if even { &mut lon_range } else { &mut lat_range };
            let mid = (range.0 + range.1) / 2.0;
            if (index >> bit) & 1 == 1 {
                range.0 = mid;
            } else {
                range.1 = mid;
            }
            even = !even;
        }
    }
    Some((lat_range, lon_range))
}

/// `GEOHASH_ENCODE(point, [precision])` or `GEOHASH_ENCODE(lat, lon,
/// [precision])`: the geohash of the point, `precision` characters long (1
/// to 12, 12 by default). Points that share a prefix share a cell, so a
/// prefix is what to group or index nearby points by: 5 characters are
/// about 5 km, 6 about 1 km, 7 about 150 m. Null for a null argument or
/// coordinates off the globe.
fn geohash_encode(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEOHASH_ENCODE";
    let usage = || {
        err(format!(
            "{NAME} requires a point and an optional precision, or lat, lon and an optional \
             precision"
        ))
    };
    if args.is_empty() || args.len() > 3 {
        return Err(usage());
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let (lat, lon, precision) = if args[0].is_number() {
        match args.get(1) {
            None => return Err(usage()),
            Some(Value::Null) => return Ok(Value::Null),
            Some(lon) => (
                finite_number(NAME, "lat", &args[0])?,
                finite_number(NAME, "lon", lon)?,
                args.get(2),
            ),
        }
    } else {
        if args.len() > 2 {
            return Err(usage());
        }
        let p = point_arg(NAME, "the first argument", &args[0])?;
        (p.lat, p.lon, args.get(1))
    };
    let precision = match precision {
        None | Some(Value::Null) => MAX_PRECISION,
        Some(v) => super::super::array::as_count(v)
            .filter(|p| (1..=MAX_PRECISION).contains(p))
            .ok_or_else(|| {
                err(format!(
                    "{NAME}: the precision is an integer from 1 to {MAX_PRECISION}"
                ))
            })?,
    };
    if !valid_lat_lon(lat, lon) {
        return Ok(Value::Null);
    }
    Ok(Value::String(encode(lat, lon, precision as usize)))
}

/// `GEOHASH_DECODE(hash)`: the cell a geohash stands for, `{lat, lon,
/// bbox}`: its centre (an object every geo function takes as a point) and
/// its bounds `[min_lon, min_lat, max_lon, max_lat]`.
fn geohash_decode(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEOHASH_DECODE";
    if args.len() != 1 {
        return Err(err(format!("{NAME} requires 1 argument: a geohash")));
    }
    let hash = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::String(s) => s,
        _ => return Err(err(format!("{NAME}: a geohash is text, like \"u09tvw\""))),
    };
    let Some((lat, lon)) = decode(hash) else {
        return Err(err(format!(
            "{NAME}: '{hash}' is not a geohash (1 to {MAX_DECODED} characters among \
             0123456789bcdefghjkmnpqrstuvwxyz)"
        )));
    };
    Ok(json!({
        "lat": (lat.0 + lat.1) / 2.0,
        "lon": (lon.0 + lon.1) / 2.0,
        "bbox": [lon.0, lat.0, lon.1, lat.1],
    }))
}

// ---------------------------------------------------------------------------
// Centroid
// ---------------------------------------------------------------------------

fn mean(pts: &[Pt]) -> Pt {
    let n = pts.len().max(1) as f64;
    let (x, y) = pts.iter().fold((0.0, 0.0), |(x, y), p| (x + p.0, y + p.1));
    (x / n, y / n)
}

/// The area of a ring (unsigned, in square degrees) and its centroid.
/// Computed from the ring's first vertex, so that large coordinates do not
/// cancel in the products.
fn ring_centroid(r: &Ring) -> (f64, Pt) {
    let o = r[0];
    let (mut twice, mut cx, mut cy) = (0.0, 0.0, 0.0);
    for i in 0..r.len() {
        let p = (r[i].0 - o.0, r[i].1 - o.1);
        let q = r[(i + 1) % r.len()];
        let q = (q.0 - o.0, q.1 - o.1);
        let cross = p.0 * q.1 - q.0 * p.1;
        twice += cross;
        cx += (p.0 + q.0) * cross;
        cy += (p.1 + q.1) * cross;
    }
    if twice == 0.0 {
        return (0.0, mean(r));
    }
    (
        (twice / 2.0).abs(),
        (o.0 + cx / (3.0 * twice), o.1 + cy / (3.0 * twice)),
    )
}

/// The centre of mass of polygons, their holes taken out; the average of
/// their outer vertices when they cover no area.
fn polys_centroid(polys: &[Poly]) -> Pt {
    let (mut area, mut x, mut y) = (0.0, 0.0, 0.0);
    for poly in polys {
        for (i, ring) in poly.iter().enumerate() {
            let (a, c) = ring_centroid(ring);
            let a = if i == 0 { a } else { -a };
            area += a;
            x += a * c.0;
            y += a * c.1;
        }
    }
    if area > 0.0 {
        (x / area, y / area)
    } else {
        let outer: Vec<Pt> = polys.iter().flat_map(|p| p[0].iter().copied()).collect();
        mean(&outer)
    }
}

/// The middle of lines, each segment weighing its length; the average of
/// their vertices when they have none.
fn lines_centroid(lines: &[Vec<Pt>]) -> Pt {
    let (mut length, mut x, mut y) = (0.0, 0.0, 0.0);
    for line in lines {
        for w in line.windows(2) {
            let d = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
            length += d;
            x += d * (w[0].0 + w[1].0) / 2.0;
            y += d * (w[0].1 + w[1].1) / 2.0;
        }
    }
    if length > 0.0 {
        (x / length, y / length)
    } else {
        let all: Vec<Pt> = lines.iter().flatten().copied().collect();
        mean(&all)
    }
}

fn centroid_of(g: &Geometry) -> Pt {
    match g {
        Geometry::Point(p) => *p,
        Geometry::MultiPoint(ps) => mean(ps),
        Geometry::LineString(l) => lines_centroid(std::slice::from_ref(l)),
        Geometry::MultiLineString(ls) => lines_centroid(ls),
        Geometry::Polygon(p) => polys_centroid(std::slice::from_ref(p)),
        Geometry::MultiPolygon(ps) => polys_centroid(ps),
    }
}

// ---------------------------------------------------------------------------
// Bearing
// ---------------------------------------------------------------------------

/// `GEO_BEARING(from, to)`: the direction to set out in from one point to
/// reach the other by the shortest way (the great circle), in degrees
/// clockwise from north: 0 north, 90 east, 180 south, 270 west. 0 when the
/// two points are the same; null for a null argument or coordinates off the
/// globe.
fn geo_bearing(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEO_BEARING";
    if args.len() != 2 {
        return Err(err(format!("{NAME} requires 2 arguments: from, to")));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let a = point_arg(NAME, "the first argument", &args[0])?;
    let b = point_arg(NAME, "the second argument", &args[1])?;
    if !valid_lat_lon(a.lat, a.lon) || !valid_lat_lon(b.lat, b.lon) {
        return Ok(Value::Null);
    }
    let (lat1, lat2) = (a.lat.to_radians(), b.lat.to_radians());
    let turn = (b.lon - a.lon).to_radians();
    let y = turn.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * turn.cos();
    let degrees = y.atan2(x).to_degrees().rem_euclid(360.0);
    // (A tiny negative angle rounds up to a full turn.)
    Ok(meters(if degrees >= 360.0 { 0.0 } else { degrees }))
}

// ---------------------------------------------------------------------------
// Destination
// ---------------------------------------------------------------------------

/// `GEO_DESTINATION(start, distance, bearing)`: the point reached from
/// `start` after `distance` metres along the great circle that sets out at
/// `bearing` degrees clockwise from north, as a GeoJSON Point. Null for a
/// null argument or a start off the globe.
fn geo_destination(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEO_DESTINATION";
    if args.len() != 3 {
        return Err(err(format!(
            "{NAME} requires 3 arguments: start, distance (metres), bearing (degrees)"
        )));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let start = point_arg(NAME, "the start", &args[0])?;
    let distance = finite_number(NAME, "the distance", &args[1])?;
    let bearing = finite_number(NAME, "the bearing", &args[2])?;
    if !valid_lat_lon(start.lat, start.lon) {
        return Ok(Value::Null);
    }
    Ok(json!({"type":"Point","coordinates":destination(start.lat,start.lon,distance,bearing)}))
}

fn destination(lat: f64, lon: f64, distance: f64, bearing: f64) -> [f64; 2] {
    let angle = distance / 6_371_000.0;
    let (lat1, lon1, theta) = (lat.to_radians(), lon.to_radians(), bearing.to_radians());
    let lat2 = (lat1.sin() * angle.cos() + lat1.cos() * angle.sin() * theta.cos())
        .clamp(-1.0, 1.0)
        .asin();
    let lon2 = lon1
        + (theta.sin() * angle.sin() * lat1.cos()).atan2(angle.cos() - lat1.sin() * lat2.sin());
    // Back into -180..180.
    let lon = (lon2.to_degrees() + 540.0).rem_euclid(360.0) - 180.0;
    [lon, lat2.to_degrees()]
}

fn route(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEO_ROUTE_DISTANCE";
    let [path] = args else {
        return Err(err(format!("{NAME} requires one path")));
    };
    if path.is_null() {
        return Ok(Value::Null);
    }
    let points = if path["type"] == "LineString" {
        &path["coordinates"]
    } else {
        path
    };
    let mut total = 0.0;
    let mut last = None;
    for v in points
        .as_array()
        .ok_or_else(|| err(format!("{NAME} expects a point array or LineString")))?
    {
        let p = point_arg(NAME, "route point", v)?;
        if !valid_lat_lon(p.lat, p.lon) {
            return Ok(Value::Null);
        }
        if let Some((lat, lon)) = last {
            total += distance_meters(lat, lon, p.lat, p.lon)
        }
        last = Some((p.lat, p.lon));
    }
    Ok(total.into())
}

fn buffer(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEO_BUFFER";
    if !(2..=3).contains(&args.len()) {
        return Err(err(format!(
            "{NAME} expects a point, metres and optional segments"
        )));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let p = point_arg(NAME, "center", &args[0])?;
    if !valid_lat_lon(p.lat, p.lon) {
        return Ok(Value::Null);
    }
    let radius = finite_number(NAME, "radius", &args[1])?;
    let n = args
        .get(2)
        .map_or(Some(64), Value::as_u64)
        .filter(|n| (8..=4096).contains(n))
        .ok_or_else(|| err(format!("{NAME} expects 8..4096 segments")))?;
    let angle = radius / 6371000.0;
    if radius <= 0.0
        || angle.to_degrees() >= 90.0 - p.lat.abs()
        || (angle.sin() / p.lat.to_radians().cos()).asin().to_degrees() >= 180.0 - p.lon.abs()
    {
        return Err(err(format!(
            "{NAME} requires a positive radius without crossing a pole or the antimeridian"
        )));
    }
    let mut ring: Vec<_> = (0..n)
        .map(|i| destination(p.lat, p.lon, radius, -360.0 * i as f64 / n as f64))
        .collect();
    ring.push(ring[0]);
    Ok(json!({"type":"Polygon","coordinates":[ring]}))
}
// ---------------------------------------------------------------------------
// Simplification
// ---------------------------------------------------------------------------

/// The positions of a path that Douglas-Peucker keeps: the ends, and every
/// position farther than `tolerance` metres from the segment of the
/// positions kept around it. Distances are taken on a plane tangent at the
/// path's mean latitude, which is close enough at the scale of a tolerance.
fn douglas_peucker(path: &[Pt], tolerance: f64) -> Vec<Pt> {
    if path.len() < 3 {
        return path.to_vec();
    }
    let mean_lat = path.iter().map(|p| p.1).sum::<f64>() / path.len() as f64;
    let k = 6_371_000.0 * std::f64::consts::PI / 180.0;
    let kx = k * mean_lat.to_radians().cos();
    let xy: Vec<(f64, f64)> = path.iter().map(|p| (p.0 * kx, p.1 * k)).collect();
    let distance = |p: (f64, f64), a: (f64, f64), b: (f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        if len2 == 0.0 {
            return (p.0 - a.0).hypot(p.1 - a.1);
        }
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0);
        (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
    };
    let mut keep = vec![false; path.len()];
    keep[0] = true;
    keep[path.len() - 1] = true;
    // An explicit stack: a long track does not recurse once per position.
    let mut stack = vec![(0, path.len() - 1)];
    while let Some((first, last)) = stack.pop() {
        let mut farthest = (0.0, first);
        for i in first + 1..last {
            let d = distance(xy[i], xy[first], xy[last]);
            if d > farthest.0 {
                farthest = (d, i);
            }
        }
        if farthest.0 > tolerance {
            keep[farthest.1] = true;
            stack.push((first, farthest.1));
            stack.push((farthest.1, last));
        }
    }
    path.iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(p, _)| *p)
        .collect()
}

/// A ring simplified, closed for the run and opened again; a ring that
/// would keep fewer than three positions is kept as it is, so that the
/// polygon stays a polygon.
fn simplify_ring(ring: &Ring, tolerance: f64) -> Ring {
    let mut closed = ring.clone();
    closed.push(ring[0]);
    let mut kept = douglas_peucker(&closed, tolerance);
    kept.pop();
    if kept.len() < 3 {
        ring.clone()
    } else {
        kept
    }
}

fn pos(p: &Pt) -> Value {
    json!([p.0, p.1])
}

fn path_json(path: &[Pt]) -> Value {
    Value::Array(path.iter().map(pos).collect())
}

/// A ring as GeoJSON writes it: closed by its first position.
fn ring_json(ring: &Ring) -> Value {
    Value::Array(ring.iter().chain(ring.first()).map(pos).collect())
}

fn poly_json(poly: &Poly) -> Value {
    Value::Array(poly.iter().map(ring_json).collect())
}

/// `GEO_SIMPLIFY(geometry, tolerance)`: the geometry with fewer positions,
/// none of those left out farther than `tolerance` metres from the shape
/// that remains (Douglas-Peucker), as GeoJSON of the same type. Points are
/// returned as they are.
fn geo_simplify(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "GEO_SIMPLIFY";
    if args.len() != 2 {
        return Err(err(format!(
            "{NAME} requires 2 arguments: geometry, tolerance (metres)"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let g = geometry_arg(NAME, &args[0])?;
    let tolerance = args[1]
        .as_f64()
        .filter(|t| t.is_finite() && *t >= 0.0)
        .ok_or_else(|| err(format!("{NAME}: the tolerance is a number of metres >= 0")))?;
    // Off the globe, as GEO_LENGTH: null rather than a shape in metres
    // measured on positions that are not on the Earth.
    if parts(&g)
        .points
        .iter()
        .any(|&(lon, lat)| !valid_lat_lon(lat, lon))
    {
        return Ok(Value::Null);
    }
    let line = |l: &Vec<Pt>| path_json(&douglas_peucker(l, tolerance));
    let poly = |p: &Poly| -> Poly { p.iter().map(|r| simplify_ring(r, tolerance)).collect() };
    Ok(match &g {
        Geometry::Point(p) => json!({ "type": "Point", "coordinates": pos(p) }),
        Geometry::MultiPoint(ps) => json!({ "type": "MultiPoint", "coordinates": path_json(ps) }),
        Geometry::LineString(l) => json!({ "type": "LineString", "coordinates": line(l) }),
        Geometry::MultiLineString(ls) => json!({
            "type": "MultiLineString",
            "coordinates": Value::Array(ls.iter().map(line).collect()),
        }),
        Geometry::Polygon(p) => json!({ "type": "Polygon", "coordinates": poly_json(&poly(p)) }),
        Geometry::MultiPolygon(ps) => json!({
            "type": "MultiPolygon",
            "coordinates": Value::Array(ps.iter().map(|p| poly_json(&poly(p))).collect()),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn near(v: &Value, want: f64, within: f64) {
        let got = v.as_f64().unwrap_or(f64::NAN);
        assert!((got - want).abs() <= within, "{got} is not {want}");
    }

    #[test]
    fn geohash_known_values() {
        // The examples of the geohash article: 57.64911, 10.40744.
        assert_eq!(
            call(
                "GEOHASH_ENCODE",
                &[json!(57.64911), json!(10.40744), json!(11)]
            ),
            json!("u4pruydqqvj")
        );
        assert_eq!(
            call("GEOHASH_ENCODE", &[json!([10.40744, 57.64911]), json!(11)]),
            json!("u4pruydqqvj")
        );
        assert_eq!(
            call(
                "GEOHASH_ENCODE",
                &[json!({"lat": 57.64911, "lon": 10.40744}), json!(5)]
            ),
            json!("u4pru")
        );
        assert_eq!(
            call("GEOHASH_ENCODE", &[json!(42.6), json!(-5.6), json!(5)]),
            json!("ezs42")
        );
        // 12 characters by default; every prefix is the coarser hash.
        let full = call("GEOHASH_ENCODE", &[json!(48.8566), json!(2.3522)]);
        let full = full.as_str().unwrap();
        assert_eq!(full.len(), 12);
        for n in 1..=12u64 {
            assert_eq!(
                call("GEOHASH_ENCODE", &[json!(48.8566), json!(2.3522), json!(n)]),
                json!(full[..n as usize])
            );
        }
        // The corners of the globe.
        assert_eq!(
            call("GEOHASH_ENCODE", &[json!(-90), json!(-180), json!(4)]),
            json!("0000")
        );
        assert_eq!(
            call("GEOHASH_ENCODE", &[json!(90), json!(180), json!(4)]),
            json!("zzzz")
        );
    }

    #[test]
    fn geohash_decode_gives_the_cell() {
        let cell = call("GEOHASH_DECODE", &[json!("ezs42")]);
        near(&cell["lat"], 42.605, 0.001);
        near(&cell["lon"], -5.603, 0.001);
        let bbox = cell["bbox"].as_array().unwrap();
        near(&bbox[0], -5.625, 1e-9);
        near(&bbox[1], 42.583_007_812_5, 1e-9);
        near(&bbox[2], -5.581_054_687_5, 1e-9);
        near(&bbox[3], 42.626_953_125, 1e-9);
        // Upper case reads the same; the centre is a point for the others.
        assert_eq!(call("GEOHASH_DECODE", &[json!("EZS42")]), cell);
        assert_eq!(
            call("GEOHASH_ENCODE", &[cell.clone(), json!(5)]),
            json!("ezs42")
        );
        // A point decodes to within its cell.
        let hash = call("GEOHASH_ENCODE", &[json!(48.8566), json!(2.3522)]);
        let back = call("GEOHASH_DECODE", &[hash]);
        near(&back["lat"], 48.8566, 1e-6);
        near(&back["lon"], 2.3522, 1e-6);
    }

    #[test]
    fn geohash_nulls_and_errors() {
        assert_eq!(call("GEOHASH_ENCODE", &[Value::Null]), Value::Null);
        assert_eq!(
            call("GEOHASH_ENCODE", &[Value::Null, json!(2.0), json!(5)]),
            Value::Null
        );
        assert_eq!(
            call("GEOHASH_ENCODE", &[json!(48.0), Value::Null]),
            Value::Null
        );
        // Off the globe.
        assert_eq!(call("GEOHASH_ENCODE", &[json!(91), json!(0)]), Value::Null);
        assert!(evaluate("GEOHASH_ENCODE", &[]).is_err());
        assert!(evaluate("GEOHASH_ENCODE", &[json!(48.0)]).is_err());
        assert!(evaluate("GEOHASH_ENCODE", &[json!(48.0), json!(2.0), json!(0)]).is_err());
        assert!(evaluate("GEOHASH_ENCODE", &[json!(48.0), json!(2.0), json!(13)]).is_err());
        assert!(evaluate("GEOHASH_ENCODE", &[json!("paris")]).is_err());
        assert!(evaluate("GEOHASH_ENCODE", &[json!([2.0, 48.0]), json!(5), json!(1)]).is_err());
        assert_eq!(call("GEOHASH_DECODE", &[Value::Null]), Value::Null);
        // 'a', 'i', 'l' and 'o' are not in the alphabet.
        assert!(evaluate("GEOHASH_DECODE", &[json!("paris")]).is_err());
        assert!(evaluate("GEOHASH_DECODE", &[json!("")]).is_err());
        assert!(evaluate("GEOHASH_DECODE", &[json!(12)]).is_err());
        assert!(evaluate("GEOHASH_DECODE", &[json!("0".repeat(21))]).is_err());
    }

    fn point(v: &Value) -> (f64, f64) {
        assert_eq!(v["type"], json!("Point"));
        let c = v["coordinates"].as_array().unwrap();
        (c[0].as_f64().unwrap(), c[1].as_f64().unwrap())
    }

    fn at(v: &Value, lon: f64, lat: f64) {
        let (x, y) = point(v);
        assert!(
            (x - lon).abs() < 1e-9 && (y - lat).abs() < 1e-9,
            "({x}, {y}) is not ({lon}, {lat})"
        );
    }

    #[test]
    fn centroid_weighs_area_not_vertices() {
        // A square, however many vertices one of its sides has.
        let square = json!([[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]]);
        at(&call("GEO_CENTROID", &[square]), 1.0, 1.0);
        let dense = json!({"type": "Polygon", "coordinates": [[
            [0, 0], [0.5, 0], [1, 0], [1.5, 0], [1.75, 0], [2, 0], [2, 2], [0, 2], [0, 0]
        ]]});
        at(&call("GEO_CENTROID", &[dense]), 1.0, 1.0);
        // An L: three unit squares.
        let l = json!({"type": "Polygon", "coordinates": [[
            [0, 0], [2, 0], [2, 1], [1, 1], [1, 2], [0, 2], [0, 0]
        ]]});
        at(
            &call("GEO_CENTROID", std::slice::from_ref(&l)),
            2.5 / 3.0,
            2.5 / 3.0,
        );
        // The same ring the other way round.
        let mut reversed = l["coordinates"][0].as_array().unwrap().clone();
        reversed.reverse();
        at(
            &call(
                "GEO_CENTROID",
                &[json!({"type": "Polygon", "coordinates": [reversed]})],
            ),
            2.5 / 3.0,
            2.5 / 3.0,
        );
        // Far from the origin.
        let far = json!({"type": "Polygon", "coordinates": [[
            [100, 50], [102, 50], [102, 52], [100, 52], [100, 50]
        ]]});
        at(&call("GEO_CENTROID", &[far]), 101.0, 51.0);
    }

    #[test]
    fn centroid_with_holes_and_many_polygons() {
        // A 4 × 2 rectangle with its right half cut out but for a frame…
        // simpler: a hole on the right pulls the centroid to the left.
        let holed = json!({"type": "Polygon", "coordinates": [
            [[0, 0], [4, 0], [4, 2], [0, 2], [0, 0]],
            [[2, 0.5], [3, 0.5], [3, 1.5], [2, 1.5], [2, 0.5]]
        ]});
        // (8 × 2 − 1 × 2.5) / 7
        at(&call("GEO_CENTROID", &[holed]), 13.5 / 7.0, 1.0);
        // Two squares, one four times the other's area.
        let two = json!({"type": "MultiPolygon", "coordinates": [
            [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]],
            [[[10, 0], [11, 0], [11, 1], [10, 1], [10, 0]]]
        ]});
        at(
            &call("GEO_CENTROID", &[two]),
            (4.0 * 1.0 + 10.5) / 5.0,
            (4.0 * 1.0 + 0.5) / 5.0,
        );
    }

    #[test]
    fn centroid_of_points_and_lines() {
        at(&call("GEO_CENTROID", &[json!([2.35, 48.85])]), 2.35, 48.85);
        at(
            &call("GEO_CENTROID", &[json!({"lat": 48.85, "lon": 2.35})]),
            2.35,
            48.85,
        );
        let points = json!({"type": "MultiPoint", "coordinates": [[0, 0], [2, 0], [4, 6]]});
        at(&call("GEO_CENTROID", &[points]), 2.0, 2.0);
        // Two segments of the same length: between their middles.
        let line = json!({"type": "LineString", "coordinates": [[0, 0], [2, 0], [2, 2]]});
        at(&call("GEO_CENTROID", &[line]), 1.5, 0.5);
        // A long segment weighs more than a short one.
        let uneven = json!({"type": "LineString", "coordinates": [[0, 0], [3, 0], [3, 1]]});
        at(
            &call("GEO_CENTROID", &[uneven]),
            (3.0 * 1.5 + 3.0) / 4.0,
            0.5 / 4.0,
        );
        assert_eq!(call("GEO_CENTROID", &[Value::Null]), Value::Null);
        assert!(evaluate("GEO_CENTROID", &[json!("nowhere")]).is_err());
        assert!(evaluate("GEO_CENTROID", &[]).is_err());
    }

    #[test]
    fn bbox() {
        let line = json!({"type": "LineString", "coordinates": [[2, 48], [-1, 51], [3, 47]]});
        assert_eq!(call("GEO_BBOX", &[line]), json!([-1.0, 47.0, 3.0, 51.0]));
        assert_eq!(
            call("GEO_BBOX", &[json!([2.35, 48.85])]),
            json!([2.35, 48.85, 2.35, 48.85])
        );
        let two = json!({"type": "MultiPolygon", "coordinates": [
            [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]],
            [[[10, -3], [11, -3], [11, 1], [10, 1], [10, -3]]]
        ]});
        assert_eq!(call("GEO_BBOX", &[two]), json!([0.0, -3.0, 11.0, 2.0]));
        assert_eq!(call("GEO_BBOX", &[Value::Null]), Value::Null);
        assert!(evaluate("GEO_BBOX", &[json!(1)]).is_err());
    }

    #[test]
    fn length() {
        // One degree of the equator.
        let degree = 6_371_000.0 * std::f64::consts::PI / 180.0;
        let line = json!({"type": "LineString", "coordinates": [[0, 0], [1, 0]]});
        near(&call("GEO_LENGTH", &[line]), degree, 1e-6);
        let bent = json!({"type": "LineString", "coordinates": [[0, 0], [1, 0], [1, 1]]});
        near(&call("GEO_LENGTH", &[bent]), 2.0 * degree, 1e-6);
        let lines = json!({"type": "MultiLineString", "coordinates": [
            [[0, 0], [1, 0]], [[5, 0], [5, 2]]
        ]});
        near(&call("GEO_LENGTH", &[lines]), 3.0 * degree, 1e-6);
        // A polygon: its perimeter, the closing side included.
        let square = json!([[[0, 0], [0, 1], [1, 1], [1, 0], [0, 0]]]);
        let side_at_1 = degree * 1.0f64.to_radians().cos();
        let got = call("GEO_LENGTH", &[square]).as_f64().unwrap();
        assert!((got - (3.0 * degree + side_at_1)).abs() < 1.0, "{got}");
        // A point has none.
        assert_eq!(
            call("GEO_LENGTH", &[json!([2.35, 48.85])]).to_string(),
            "0.0"
        );
        assert_eq!(call("GEO_LENGTH", &[Value::Null]), Value::Null);
        // A vertex off the globe gives null, as GEO_DISTANCE does.
        let line = |a: [i32; 2], b: [i32; 2]| json!({"type": "LineString", "coordinates": [a, b]});
        assert_eq!(call("GEO_LENGTH", &[line([0, 0], [0, 95])]), Value::Null);
        assert_eq!(call("GEO_LENGTH", &[line([0, 0], [181, 0])]), Value::Null);
        // The edges of the ranges are on the globe: pole to pole is half a turn.
        near(
            &call("GEO_LENGTH", &[line([0, -90], [0, 90])]),
            180.0 * degree,
            1e-3,
        );
    }

    #[test]
    fn bearing() {
        let origin = json!([0, 0]);
        near(
            &call("GEO_BEARING", &[origin.clone(), json!([0, 1])]),
            0.0,
            1e-9,
        );
        near(
            &call("GEO_BEARING", &[origin.clone(), json!([1, 0])]),
            90.0,
            1e-9,
        );
        near(
            &call("GEO_BEARING", &[origin.clone(), json!([0, -1])]),
            180.0,
            1e-9,
        );
        near(
            &call("GEO_BEARING", &[origin.clone(), json!([-1, 0])]),
            270.0,
            1e-9,
        );
        near(
            &call("GEO_BEARING", &[origin.clone(), origin.clone()]),
            0.0,
            0.0,
        );
        // Paris to London: north-west.
        let paris = json!({"lat": 48.8566, "lon": 2.3522});
        let london = json!({"type": "Point", "coordinates": [-0.1278, 51.5074]});
        near(
            &call("GEO_BEARING", &[paris.clone(), london.clone()]),
            330.02,
            0.01,
        );
        // And back: not the opposite, the great circle turns on the way.
        near(&call("GEO_BEARING", &[london, paris]), 148.12, 0.01);
        assert_eq!(
            call("GEO_BEARING", &[Value::Null, origin.clone()]),
            Value::Null
        );
        assert_eq!(
            call("GEO_BEARING", &[origin.clone(), json!([0, 95])]),
            Value::Null
        );
        assert!(evaluate("GEO_BEARING", std::slice::from_ref(&origin)).is_err());
        let line = json!({"type": "LineString", "coordinates": [[0, 0], [1, 0]]});
        assert!(evaluate("GEO_BEARING", &[origin, line]).is_err());
    }

    #[test]
    fn destination() {
        // A degree of the equator is 111,195 m on this sphere.
        let degree = 6_371_000.0 * std::f64::consts::PI / 180.0;
        let east = call(
            "GEO_DESTINATION",
            &[json!([0, 0]), json!(degree), json!(90)],
        );
        let c = east["coordinates"].as_array().unwrap();
        near(&c[0], 1.0, 1e-9);
        near(&c[1], 0.0, 1e-9);
        let north = call(
            "GEO_DESTINATION",
            &[json!([10, 20]), json!(degree), json!(0)],
        );
        let c = north["coordinates"].as_array().unwrap();
        near(&c[0], 10.0, 1e-9);
        near(&c[1], 21.0, 1e-9);
        // Back the way we came: the bearing from the end to the start.
        let paris = json!({"lat": 48.8566, "lon": 2.3522});
        let far = call(
            "GEO_DESTINATION",
            &[paris.clone(), json!(400_000), json!(135)],
        );
        let bearing = call("GEO_BEARING", &[paris, far]);
        near(&bearing, 135.0, 1e-9);
        // Across the antimeridian, the longitude wraps.
        let west = call(
            "GEO_DESTINATION",
            &[json!([179.5, 0]), json!(degree), json!(90)],
        );
        near(&west["coordinates"][0], -179.5, 1e-9);
        assert_eq!(
            call("GEO_DESTINATION", &[Value::Null, json!(1), json!(1)]),
            Value::Null
        );
        assert_eq!(
            call("GEO_DESTINATION", &[json!([0, 95]), json!(1), json!(1)]),
            Value::Null
        );
        assert!(evaluate("GEO_DESTINATION", &[json!([0, 0]), json!("far"), json!(1)]).is_err());
        assert!(evaluate("GEO_DESTINATION", &[json!([0, 0]), json!(1)]).is_err());
    }

    #[test]
    fn simplify() {
        assert_eq!(
            call(
                "GEO_SIMPLIFY",
                &[
                    json!({"type": "LineString", "coordinates": [[0, 0], [0, 95]]}),
                    json!(10)
                ]
            ),
            Value::Null
        );
        // A line that wanders 50 m off a straight path, then goes on.
        let line = json!({"type": "LineString", "coordinates": [
            [2.0, 48.0], [2.001, 48.0004], [2.002, 48.0], [2.01, 48.0], [2.02, 48.01]
        ]});
        // 0.0004 degrees of latitude is about 44 m.
        let loose = call("GEO_SIMPLIFY", &[line.clone(), json!(100)]);
        assert_eq!(
            loose["coordinates"],
            json!([[2.0, 48.0], [2.01, 48.0], [2.02, 48.01]])
        );
        let tight = call("GEO_SIMPLIFY", &[line.clone(), json!(10)]);
        assert_eq!(tight["coordinates"].as_array().unwrap().len(), 5);
        assert_eq!(tight["type"], json!("LineString"));
        // A polygon keeps its type, its closing position and three corners
        // at least.
        let square = json!([[[0, 0], [1, 0], [1, 0.000001], [1, 1], [0, 1], [0, 0]]]);
        let s = call("GEO_SIMPLIFY", &[square, json!(1000)]);
        assert_eq!(s["type"], json!("Polygon"));
        let ring = s["coordinates"][0].as_array().unwrap();
        assert_eq!(ring.first(), ring.last());
        assert!(ring.len() >= 4, "{ring:?}");
        let tiny = json!([[[0, 0], [0.00001, 0], [0.00001, 0.00001], [0, 0]]]);
        let t = call("GEO_SIMPLIFY", &[tiny, json!(1_000_000)]);
        assert_eq!(t["coordinates"][0].as_array().unwrap().len(), 4);
        // A point is left alone.
        assert_eq!(
            call("GEO_SIMPLIFY", &[json!([2, 48]), json!(10)]),
            json!({"type": "Point", "coordinates": [2.0, 48.0]})
        );
        assert_eq!(call("GEO_SIMPLIFY", &[Value::Null, json!(1)]), Value::Null);
        assert!(evaluate("GEO_SIMPLIFY", &[line.clone(), json!(-1)]).is_err());
        assert!(evaluate("GEO_SIMPLIFY", &[line, json!("1m")]).is_err());
        assert!(evaluate("GEO_SIMPLIFY", &[json!("x"), json!(1)]).is_err());
    }
}
