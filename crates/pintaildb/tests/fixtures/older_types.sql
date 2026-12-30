-- Types made of types as versions up to 0.3.0 write them, without the types that they were made of. Version 0.3.0 wrote
-- older_types.db with it:
--   rm -f older_types.db; pintaildb :memory: < older_types.sql
ATTACH 'older_types.db' AS f (BLOCK_SIZE 16384);
USE f;
CREATE TYPE a AS ENUM ('x');
CREATE TYPE b AS STRUCT(m a);
CREATE TYPE c AS b[];
CREATE TABLE t (i c);
INSERT INTO t VALUES ([{'m': 'x'}]);
CREATE TYPE alone AS ENUM ('y');
CREATE TYPE alone_list AS alone[];
CREATE TYPE base AS ENUM ('z');
CREATE TYPE alias AS base;
CREATE TABLE u (i alias);
INSERT INTO u VALUES ('z');
CREATE TYPE label AS VARCHAR;
CREATE TYPE label_struct AS STRUCT(m label);
CREATE TABLE v (i label_struct);
INSERT INTO v VALUES ({'m': 'x'});
