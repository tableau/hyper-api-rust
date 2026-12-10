// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

import type { RecordBatch, Schema, Table } from 'apache-arrow';
import type { Connection, TableDefinition } from './index.js';

/**
 * Executes a SQL query and returns an Apache Arrow Table.
 */
export function tableFromQuery(conn: Connection, sql: string): Promise<Table>;

/**
 * Exports an entire table as an Apache Arrow Table.
 */
export function exportTable(conn: Connection, tableName: string): Promise<Table>;

/**
 * Executes a SQL query and returns an array of Arrow RecordBatches.
 */
export function batchesFromQuery(conn: Connection, sql: string): Promise<RecordBatch[]>;

/**
 * Executes a SQL query and returns Arrow IPC file-format bytes (`.arrow`).
 */
export function queryToArrowFile(conn: Connection, sql: string): Promise<Uint8Array>;

/**
 * Inserts data from an Apache Arrow Table into a Hyper table.
 */
export function insertFromTable(conn: Connection, tableDef: TableDefinition, arrowTable: Table): Promise<number>;

/**
 * Returns the Arrow schema for a Hyper query without fetching data.
 */
export function querySchema(conn: Connection, sql: string): Promise<Schema>;
