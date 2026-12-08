//! H3, Uber's grid of hexagons over the globe: `H3_CELL`, `H3_NEIGHBORS`,
//! `H3_BOUNDARY`, `H3_CENTER` (with the `h3o` crate).
//!
//! A cell is written as H3 writes it, 15 hexadecimal digits
//! (`"8a1fb46622dffff"`). Its resolution, from 0 to 15, sets its size: about
//! 1,100 km across at 0, 1.4 km at 7, 70 m at 10, under 1 m at 15. Unlike a
//! geohash cell, every cell of one resolution has nearly the same area, and
//! every neighbour shares an edge, which is what grouping and counting
//! nearby points want.

use super::{point_arg, valid_lat_lon};
use crate::error::{DbError, DbResult};
use h3o::{CellIndex, LatLng, Resolution};
use serde_json::{json, Value};
use std::str::FromStr;

/// The widest ring H3_NEIGHBORS walks: 30,301 cells.
const MAX_K: u64 = 100;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    Ok(Some(match name {
        "H3_CELL" => h3_cell(args)?,
        "H3_NEIGHBORS" => h3_neighbors(args)?,
        "H3_BOUNDARY" | "H3_CENTER" => {
            if args.len() != 1 {
                return Err(err(format!("{name} requires 1 argument: an H3 cell")));
            }
            let Some(cell) = cell_arg(name, &args[0])? else {
                return Ok(Some(Value::Null));
            };
            if name == "H3_CENTER" {
                let c = LatLng::from(cell);
                json!({ "type": "Point", "coordinates": [c.lng(), c.lat()] })
            } else {
                let corners: Vec<(f64, f64)> =
                    cell.boundary().iter().map(|p| (p.lng(), p.lat())).collect();
                boundary_json(&corners)
            }
        }
        _ => return Ok(None),
    }))
}

/// A closed ring of `(lon, lat)` corners as GeoJSON positions.
fn ring_json(corners: &[(f64, f64)]) -> Value {
    Value::Array(
        corners
            .iter()
            .chain(corners.first())
            .map(|(lon, lat)| json!([lon, lat]))
            .collect(),
    )
}

/// The corners kept on one side of the meridian `at`, in a ring whose
/// longitudes run on without a jump (Sutherland-Hodgman against one
/// half-plane; an H3 cell is convex). The crossing point is interpolated
/// along the edge.
fn clip(corners: &[(f64, f64)], at: f64, west: bool) -> Vec<(f64, f64)> {
    let inside = |p: &(f64, f64)| if west { p.0 <= at } else { p.0 >= at };
    let mut out = Vec::with_capacity(corners.len() + 2);
    for (i, a) in corners.iter().enumerate() {
        let b = &corners[(i + 1) % corners.len()];
        if inside(a) {
            out.push(*a);
        }
        if inside(a) != inside(b) {
            let f = (at - a.0) / (b.0 - a.0);
            out.push((at, a.1 + f * (b.1 - a.1)));
        }
    }
    out
}

/// A cell's outline as a GeoJSON Polygon; a cell across the antimeridian
/// as a MultiPolygon of its two sides, as RFC 7946 asks, so that
/// GEO_CONTAINS and GEO_AREA read it as the small cell it is and not as a
/// band around the globe.
fn boundary_json(corners: &[(f64, f64)]) -> Value {
    let (min, max) = corners
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), (lon, _)| {
            (lo.min(*lon), hi.max(*lon))
        });
    if max - min <= 180.0 {
        return json!({ "type": "Polygon", "coordinates": [ring_json(corners)] });
    }
    // Longitudes past 180 for the eastern corners, so the ring runs on.
    let shifted: Vec<(f64, f64)> = corners
        .iter()
        .map(|&(lon, lat)| (if lon < 0.0 { lon + 360.0 } else { lon }, lat))
        .collect();
    let west = clip(&shifted, 180.0, true);
    let east: Vec<(f64, f64)> = clip(&shifted, 180.0, false)
        .into_iter()
        .map(|(lon, lat)| (lon - 360.0, lat))
        .collect();
    let sides: Vec<Value> = [west, east]
        .iter()
        .filter(|side| side.len() >= 3)
        .map(|side| json!([ring_json(side)]))
        .collect();
    json!({ "type": "MultiPolygon", "coordinates": sides })
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

/// A cell given as text; `None` for null.
fn cell_arg(name: &str, v: &Value) -> DbResult<Option<CellIndex>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => CellIndex::from_str(s.trim()).map(Some).map_err(|_| {
            err(format!(
                "{name}: '{s}' is not an H3 cell (15 hexadecimal digits, as H3_CELL writes)"
            ))
        }),
        _ => Err(err(format!(
            "{name}: an H3 cell is text, as H3_CELL writes it"
        ))),
    }
}

/// `H3_CELL(point, resolution)`: the cell of that resolution the point is
/// in. Null for a null argument or a point off the globe.
fn h3_cell(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "H3_CELL";
    if args.len() != 2 {
        return Err(err(format!(
            "{NAME} requires 2 arguments: point, resolution (0 to 15)"
        )));
    }
    if args[1].is_null() {
        return Ok(Value::Null);
    }
    // The resolution is checked before a null point returns: a wrong one
    // shows on the first row.
    let resolution = super::super::array::as_count(&args[1])
        .and_then(|r| u8::try_from(r).ok())
        .and_then(|r| Resolution::try_from(r).ok())
        .ok_or_else(|| err(format!("{NAME}: the resolution is an integer from 0 to 15")))?;
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let p = point_arg(NAME, "the point", &args[0])?;
    if !valid_lat_lon(p.lat, p.lon) {
        return Ok(Value::Null);
    }
    let Ok(at) = LatLng::new(p.lat, p.lon) else {
        return Ok(Value::Null);
    };
    Ok(Value::String(at.to_cell(resolution).to_string()))
}

/// `H3_NEIGHBORS(cell, [k])`: the cell and every cell at most `k` steps
/// away (1 by default: the cell and its 6 neighbours), the nearest first,
/// then in the order of their index.
fn h3_neighbors(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "H3_NEIGHBORS";
    if args.is_empty() || args.len() > 2 {
        return Err(err(format!(
            "{NAME} requires 1-2 arguments: cell, [k (steps, 1 by default)]"
        )));
    }
    let Some(cell) = cell_arg(NAME, &args[0])? else {
        return Ok(Value::Null);
    };
    let k = match args.get(1) {
        None | Some(Value::Null) => 1,
        Some(v) => super::super::array::as_count(v)
            .filter(|k| *k <= MAX_K)
            .ok_or_else(|| err(format!("{NAME}: k is an integer from 0 to {MAX_K}")))?,
    };
    let mut disk: Vec<CellIndex> = cell.grid_disk(u32::try_from(k).unwrap_or(1));
    disk.sort_by_key(|c| (cell.grid_distance(*c).unwrap_or(i32::MAX), u64::from(*c)));
    Ok(Value::Array(
        disk.iter().map(|c| Value::String(c.to_string())).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    #[test]
    fn cells() {
        // The example of the H3 documentation: 37.775938728915946,
        // -122.41795063018799 at resolution 9.
        assert_eq!(
            call(
                "H3_CELL",
                &[
                    json!({"lat": 37.775_938_728_915_946, "lon": -122.417_950_630_187_99}),
                    json!(9)
                ]
            ),
            json!("8928308280fffff")
        );
        // [lon, lat] as every GEO_* function reads it.
        let paris = call("H3_CELL", &[json!([2.3522, 48.8566]), json!(7)]);
        assert_eq!(paris.as_str().unwrap().len(), 15);
        // Its center is in the cell, close to the point.
        let center = call("H3_CENTER", std::slice::from_ref(&paris));
        let c = center["coordinates"].as_array().unwrap();
        assert!((c[0].as_f64().unwrap() - 2.3522).abs() < 0.02);
        assert!((c[1].as_f64().unwrap() - 48.8566).abs() < 0.02);
        assert_eq!(
            call("H3_CELL", &[center, json!(7)]),
            paris,
            "the center is in its own cell"
        );
        // A hexagon here: 6 corners, closed. (A cell cut by an edge of the
        // icosahedron H3 is built on has more, and 12 cells are pentagons.)
        let b = call("H3_BOUNDARY", std::slice::from_ref(&paris));
        assert_eq!(b["type"], json!("Polygon"));
        let ring = b["coordinates"][0].as_array().unwrap();
        assert_eq!(ring.len(), 7);
        assert_eq!(ring.first(), ring.last());
        // The cell and its 6 neighbours, the cell first.
        let n = call("H3_NEIGHBORS", std::slice::from_ref(&paris));
        let n = n.as_array().unwrap();
        assert_eq!(n.len(), 7);
        assert_eq!(n[0], paris);
        assert_eq!(
            call("H3_NEIGHBORS", &[paris.clone(), json!(2)])
                .as_array()
                .unwrap()
                .len(),
            19
        );
        assert_eq!(
            call("H3_NEIGHBORS", &[paris.clone(), json!(0)]),
            json!([paris])
        );
    }

    #[test]
    fn across_the_antimeridian() {
        let cell = call("H3_CELL", &[json!([180, 0]), json!(3)]);
        let b = call("H3_BOUNDARY", std::slice::from_ref(&cell));
        assert_eq!(b["type"], json!("MultiPolygon"));
        let sides = b["coordinates"].as_array().unwrap();
        assert_eq!(sides.len(), 2);
        for side in sides {
            let ring = side[0].as_array().unwrap();
            assert_eq!(ring.first(), ring.last());
            let lons: Vec<f64> = ring.iter().map(|p| p[0].as_f64().unwrap()).collect();
            // Each side stays on its own side of the antimeridian.
            assert!(
                lons.iter().all(|l| *l >= 170.0) || lons.iter().all(|l| *l <= -170.0),
                "{lons:?}"
            );
        }
        // A cell far from it is a plain polygon.
        let paris = call("H3_CELL", &[json!([2.35, 48.86]), json!(3)]);
        assert_eq!(call("H3_BOUNDARY", &[paris])["type"], json!("Polygon"));
    }

    #[test]
    fn edges() {
        assert_eq!(call("H3_CELL", &[Value::Null, json!(7)]), Value::Null);
        assert!(evaluate("H3_CELL", &[Value::Null, json!(99)]).is_err());
        assert_eq!(call("H3_CELL", &[json!([0, 95]), json!(7)]), Value::Null);
        assert_eq!(call("H3_BOUNDARY", &[Value::Null]), Value::Null);
        assert_eq!(call("H3_NEIGHBORS", &[Value::Null]), Value::Null);
        assert!(evaluate("H3_CELL", &[json!([0, 0]), json!(16)]).is_err());
        assert!(evaluate("H3_CELL", &[json!([0, 0]), json!(-1)]).is_err());
        assert!(evaluate("H3_CELL", &[json!("x"), json!(7)]).is_err());
        assert!(evaluate("H3_BOUNDARY", &[json!("nope")]).is_err());
        assert!(evaluate("H3_BOUNDARY", &[json!(12)]).is_err());
        assert!(evaluate("H3_NEIGHBORS", &[json!("8928308280fffff"), json!(101)]).is_err());
    }
}
