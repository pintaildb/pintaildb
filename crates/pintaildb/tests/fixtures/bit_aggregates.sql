-- What bit_and, bit_or and bit_xor could be used for up to 0.2.x, over types they refuse now. Version 0.2.3 wrote
-- bit_aggregates.db with it:
--   rm -f bit_aggregates.db; pintaildb :memory: < bit_aggregates.sql
ATTACH 'bit_aggregates.db' AS f (BLOCK_SIZE 16384);
USE f;
CREATE TABLE t (g INTEGER, i INTEGER, b BIT, d DECIMAL(4,0), ds DECIMAL(4,0)[]);
INSERT INTO t VALUES (1, 5, '101', 5, [5, 8]), (1, 9, '110', 9, NULL), (2, 12, '011', 12, [2]);
CREATE VIEW of_integers AS SELECT g, bit_or(i) AS bits FROM t GROUP BY g;
CREATE VIEW of_decimals (g, bits) AS SELECT g, bit_and(d) FROM t GROUP BY g;
CREATE VIEW of_lists AS SELECT list_bit_or(ds) AS bits FROM t;
CREATE MACRO bits(x) AS bit_xor(x);
CREATE MACRO bits_table() AS TABLE SELECT bit_and(d) AS bits FROM t;
CREATE TABLE generated (n INTEGER, ds DECIMAL(4,0)[], bits DECIMAL(4,0) GENERATED ALWAYS AS (list_bit_or(ds)) VIRTUAL);
INSERT INTO generated (n, ds) VALUES (1, [5, 8]);
CREATE TABLE checked (n INTEGER, ds DECIMAL(4,0)[], CHECK (list_bit_or(ds) > 9));
INSERT INTO checked VALUES (1, [5, 8]);
CREATE TABLE defaulted (n INTEGER, d DECIMAL(4,0) DEFAULT list_bit_or([5::DECIMAL(4,0), 8]));
INSERT INTO defaulted (n) VALUES (1);
CREATE TABLE indexed (n INTEGER, ds DECIMAL(4,0)[]);
INSERT INTO indexed VALUES (1, [5, 8]), (2, [2]);
CREATE INDEX of_ds ON indexed (list_bit_or(ds));
CREATE TABLE states AS SELECT g, bit_and(i) EXPORT_STATE AS a, bit_or(i::UTINYINT) EXPORT_STATE AS o,
  bit_xor(b) EXPORT_STATE AS x, bit_or(i ORDER BY i) EXPORT_STATE AS s, sum_no_overflow(i) EXPORT_STATE AS n
  FROM t GROUP BY g ORDER BY g;
CREATE TABLE decimal_states AS SELECT g, bit_or(d ORDER BY i) EXPORT_STATE AS s, bit_or(d) EXPORT_STATE AS p
  FROM t GROUP BY g ORDER BY g;
CHECKPOINT f;
