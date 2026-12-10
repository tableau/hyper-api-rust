// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

import type { Connection, CreateMode, RowData, TlsOptions } from './index.js';

export interface ConnectionPoolOptions {
  /** Minimum idle connections to maintain. Default: `0`. */
  min?: number;
  /** Maximum total connections. Default: `10`. */
  max?: number;
  /** Close idle connections after this many milliseconds. Default: `30000`. */
  idleTimeoutMs?: number;
  /** Max milliseconds to wait for a connection (`0` = no limit). Default: `30000`. */
  acquireTimeoutMs?: number;
  /** Database creation mode. Default: `CreateMode.CreateIfNotExists`. */
  createMode?: CreateMode;
  /** TLS options for every connection, as for `ConnectionBuilder.tls()`. */
  tls?: TlsOptions;
}

export type PreparedParam = number | bigint | string | boolean | null;

/**
 * A connection pool that manages reusable Hyper database connections.
 */
export class ConnectionPool {
  constructor(endpoint: string, databasePath: string, options?: ConnectionPoolOptions);

  /** Total number of connections (idle + active). */
  get size(): number;
  /** Number of idle (available) connections. */
  get idle(): number;
  /** Number of active (in-use) connections. */
  get active(): number;
  /** Number of callers waiting for a connection. */
  get pending(): number;

  /** Acquires a connection from the pool. */
  acquire(): Promise<Connection>;
  /** Returns a connection to the pool. */
  release(conn: Connection): void;
  /** Executes a callback with an auto-managed connection. */
  use<T>(fn: (conn: Connection) => Promise<T>): Promise<T>;
  /** Shorthand: execute a query using a pooled connection. */
  query(sql: string): Promise<RowData[]>;
  /** Shorthand: run a parameterized query via a server-side prepared statement on a pooled connection. */
  queryParams(sql: string, params: PreparedParam[]): Promise<RowData[]>;
  /** Shorthand: execute a command using a pooled connection. */
  command(sql: string): Promise<number>;
  /** Closes all connections and shuts down the pool. */
  close(): Promise<void>;
}
