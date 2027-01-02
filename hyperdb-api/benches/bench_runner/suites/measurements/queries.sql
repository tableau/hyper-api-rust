-- Copyright (c) 2026, Salesforce, Inc. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0 OR MIT

-- Q1: benchmark_suite.rs QueryShape::FullScan (24 bytes/row)
SELECT id, sensor_id, value, timestamp
FROM measurements;

-- Q2: benchmark_suite.rs QueryShape::Filtered (12 bytes/row)
SELECT id, value
FROM measurements
WHERE sensor_id = 5;

-- Q3: benchmark.rs Query 2 (filtered full-width scan)
SELECT id, sensor_id, value, timestamp
FROM measurements
WHERE sensor_id = 5;

-- Q4: benchmark_suite.rs QueryShape::Aggregation
SELECT sensor_id, COUNT(*), SUM(value)
FROM measurements
GROUP BY sensor_id;

-- Q5: benchmark.rs Query 3 (server-side aggregation, ordered)
SELECT sensor_id, AVG(value), COUNT(*)
FROM measurements
GROUP BY sensor_id
ORDER BY sensor_id;

-- Q6: benchmark.rs validation aggregation
SELECT sensor_id, COUNT(*), SUM(id::BIGINT)
FROM measurements
GROUP BY sensor_id
ORDER BY sensor_id;

-- Q7: benchmark.rs persistence check (top-5)
SELECT id, sensor_id, value, timestamp
FROM measurements
ORDER BY id
LIMIT 5;
