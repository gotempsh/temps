// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The closed vocabularies `GET /v1/stats/usage` may return. The values come
// from the property contract the Temps binary enforces before it sends an
// event (`temps_core::telemetry::contract`), exported to usage-contract.json;
// a Rust test fails when that file falls behind the contract.
//
// Ingest stores whatever a client posts, so a value is only ever returned
// when it is on these lists: free text posted under a known event and
// property never reaches a response.

import contract from "./usage-contract.json";

type ValueLists = Readonly<Record<string, readonly string[]>>;

/** Per event, each property the usage breakdown groups by and its values. */
export const USAGE_EVENTS: Readonly<Record<string, ValueLists>> = contract.events;

/** Feature-inventory keys of the instance snapshot and their count bands. */
export const INVENTORY_BANDS: ValueLists = contract.inventory;

/** Suffix of every feature-inventory key (`sandboxes_bucket`). */
export const INVENTORY_SUFFIX = "_bucket";

export function isAllowedBreakdown(event: string, property: string, value: string): boolean {
  return USAGE_EVENTS[event]?.[property]?.includes(value) ?? false;
}

export function isAllowedInventory(property: string, value: string): boolean {
  return INVENTORY_BANDS[property]?.includes(value) ?? false;
}

/** Every allowed (event, property, value) triple, as parallel arrays for SQL. */
export function breakdownTriples(): { events: string[]; properties: string[]; values: string[] } {
  const triples = { events: [] as string[], properties: [] as string[], values: [] as string[] };
  for (const [event, properties] of Object.entries(USAGE_EVENTS)) {
    for (const [property, values] of Object.entries(properties)) {
      for (const value of values) {
        triples.events.push(event);
        triples.properties.push(property);
        triples.values.push(value);
      }
    }
  }
  return triples;
}

/** Every allowed (inventory key, band) pair, as parallel arrays for SQL. */
export function inventoryPairs(): { properties: string[]; values: string[] } {
  const pairs = { properties: [] as string[], values: [] as string[] };
  for (const [property, values] of Object.entries(INVENTORY_BANDS)) {
    for (const value of values) {
      pairs.properties.push(property);
      pairs.values.push(value);
    }
  }
  return pairs;
}
