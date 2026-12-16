# Geometry functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on GEOMETRY values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`st_asgeojson`](#st_asgeojson) | Returns the GeoJSON representation of the geometry `geom`, as `JSON`. |
| [`st_astext`](#st_astext) | Writes `geom` out as Well-Known Text (WKT), a readable `VARCHAR` such as `POINT (1 2)`. |
| [`st_aswkb`](#st_aswkb) | Encodes `geom` as Well-Known Binary (WKB) and returns it as a `BLOB`. |
| [`st_crs`](#st_crs) | Returns the coordinate reference system recorded in the type of `geom` (for example `EPSG:4326`) as a `VARCHAR`, or `NULL` when the type carries none. |
| [`st_geomfromgeojson`](#st_geomfromgeojson) | Converts the GeoJSON geometry object `geojson` to a `GEOMETRY`. |
| [`st_geomfromwkb`](#st_geomfromwkb) | Parses a `BLOB` holding Well-Known Binary (WKB) into a `GEOMETRY`. |
| [`st_intersects_extent`](#st_intersects_extent) | True when the bounding boxes of `geom1` and `geom2` overlap or touch. |
| [`st_setcrs`](#st_setcrs) | Returns `geom` unchanged but typed with the coordinate reference system `crs`, which must be a constant. |
| [`vertex_extract`](#vertex_extract) | Returns one coordinate of a point as a `DOUBLE`: `coordinate` is 'x', 'y', 'z' or 'm' (any case). |

## st_asgeojson

```text
st_asgeojson(geom GEOMETRY) → JSON
```

Returns the GeoJSON representation of the geometry `geom`, as `JSON`.

```sql
SELECT st_asgeojson(st_geomfromgeojson('{"type":"Point","coordinates":[1,2]}'));
```

```text
{"type":"Point","coordinates":[1.0,2.0]}
```

```sql
SELECT st_asgeojson(
    st_geomfromgeojson('{"type":"LineString","coordinates":[[0,0],[1,1]]}')
);
```

```text
{"type":"LineString","coordinates":[[0.0,0.0],[1.0,1.0]]}
```

## st_astext

```text
st_astext(geom GEOMETRY) → VARCHAR
```

Writes `geom` out as Well-Known Text (WKT), a readable `VARCHAR` such as `POINT (1 2)`.

Also: `st_aswkt`.

```sql
SELECT ST_AsText('LINESTRING(0 0, 1 1)'::GEOMETRY);
```

```text
LINESTRING (0 0, 1 1)
```

## st_aswkb

```text
st_aswkb(geom GEOMETRY) → BLOB
```

Encodes `geom` as Well-Known Binary (WKB) and returns it as a `BLOB`.

Also: `st_asbinary`.

```sql
SELECT st_aswkb('POINT(3 4)'::GEOMETRY);
```

```text
\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x08@\x00\x00\x00\x00\x00\x00\x10@
```

## st_crs

```text
st_crs(geom GEOMETRY) → VARCHAR
```

Returns the coordinate reference system recorded in the type of `geom` (for example `EPSG:4326`) as a `VARCHAR`, or `NULL` when the type carries none.

## st_geomfromgeojson

```text
st_geomfromgeojson(geojson JSON) → GEOMETRY
```

Converts the GeoJSON geometry object `geojson` to a `GEOMETRY`.

```sql
SELECT st_geomfromgeojson('{"type":"Point","coordinates":[1,2]}');
```

```text
POINT (1 2)
```

## st_geomfromwkb

```text
st_geomfromwkb(wkb BLOB) → GEOMETRY
```

Parses a `BLOB` holding Well-Known Binary (WKB) into a `GEOMETRY`. Malformed or truncated input, or trailing bytes, is an error.

```sql
SELECT ST_GeomFromWKB(X'0101000000000000000000F03F0000000000000040');
```

```text
POINT (1 2)
```

## st_intersects_extent

```text
st_intersects_extent(geom1 GEOMETRY, geom2 GEOMETRY) → BOOLEAN
```

True when the bounding boxes of `geom1` and `geom2` overlap or touch. Only the boxes are compared, not the shapes, so it is a cheap pre-filter for an exact test.

```sql
SELECT st_intersects_extent(
    'POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY, 'POINT(4 2)'::GEOMETRY
);
```

```text
true
```

## st_setcrs

```text
st_setcrs(geom GEOMETRY, crs VARCHAR) → GEOMETRY
```

Returns `geom` unchanged but typed with the coordinate reference system `crs`, which must be a constant. The coordinates are not transformed.

## vertex_extract

```text
vertex_extract(geom GEOMETRY, coordinate VARCHAR) → DOUBLE
```

Returns one coordinate of a point as a `DOUBLE`: `coordinate` is 'x', 'y', 'z' or 'm' (any case). The result is `NULL` when the point lacks that dimension, is empty, or `geom` is not a point.

```sql
SELECT vertex_extract('POINT Z (1 2 3)'::GEOMETRY, 'z');
```

```text
3.0
```
