-- Tables of named types as versions up to 0.3.0 list them, without the schema of the type. Version 0.3.0 wrote
-- named_types.db with it:
--   rm -f named_types.db; pintaildb :memory: < named_types.sql
ATTACH 'named_types.db' AS f (BLOCK_SIZE 16384);
USE f;
CREATE SCHEMA s;
CREATE TYPE mood AS ENUM ('sad', 'ok');
CREATE TABLE s.t (m mood);
INSERT INTO s.t VALUES ('ok');
CREATE TYPE s.mood AS ENUM ('x');
CREATE SCHEMA a;
CREATE SCHEMA b;
CREATE SCHEMA x;
CREATE TYPE a.size AS ENUM ('small');
CREATE TYPE b.size AS ENUM ('small');
CREATE TABLE x.t (i b.size);
INSERT INTO x.t VALUES ('small');
CREATE TYPE name AS VARCHAR;
CREATE TABLE u (n name[]);
INSERT INTO u VALUES (['a']);
CREATE TABLE s.u (n name[]);
INSERT INTO s.u VALUES (['a']);
CREATE TYPE kind AS ENUM ('old');
CREATE TABLE k (k kind);
INSERT INTO k VALUES ('old');
CREATE OR REPLACE TYPE kind AS ENUM ('other');
