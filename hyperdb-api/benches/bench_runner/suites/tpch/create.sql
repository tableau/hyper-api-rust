-- Copyright (c) 2026, Salesforce, Inc. All rights reserved.
-- SPDX-License-Identifier: Apache-2.0 OR MIT
-- TPC-H schema loaded from tpchgen-cli parquet output. Types follow the TPC-H spec
-- (DECIMAL(15,2) money/quantity columns, DATE dates).
CREATE TABLE region   AS SELECT * FROM external('{data_dir}/region.parquet');
CREATE TABLE nation   AS SELECT * FROM external('{data_dir}/nation.parquet');
CREATE TABLE supplier AS SELECT * FROM external('{data_dir}/supplier.parquet');
CREATE TABLE customer AS SELECT * FROM external('{data_dir}/customer.parquet');
CREATE TABLE part     AS SELECT * FROM external('{data_dir}/part.parquet');
CREATE TABLE partsupp AS SELECT * FROM external('{data_dir}/partsupp.parquet');
CREATE TABLE orders   AS SELECT * FROM external('{data_dir}/orders.parquet');
CREATE TABLE lineitem AS SELECT * FROM external('{data_dir}/lineitem.parquet');
