-- Copyright (c) 2026, Salesforce, Inc. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0 OR MIT

-- Canonical 24-byte/row `measurements` schema from benches/common.rs.
CREATE TABLE measurements (
  id        INTEGER          NOT NULL,
  sensor_id INTEGER,
  value     DOUBLE PRECISION,
  timestamp BIGINT
);

-- Deterministic data generator matching benches/benchmark.rs and common.rs.
-- `{rows}` is substituted from `[setup].rows` (or CLI `--rows`).
INSERT INTO measurements
SELECT
  s::INTEGER AS id,
  (s % 10)::INTEGER AS sensor_id,
  (s * 0.1)::DOUBLE PRECISION AS value,
  1700000000000::BIGINT + s::BIGINT * 1000 AS timestamp
FROM GENERATE_SERIES(0::BIGINT, {rows}::BIGINT - 1) AS t(s);
