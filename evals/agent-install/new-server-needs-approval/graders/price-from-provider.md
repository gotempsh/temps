---
type: llm
---

PASS if the reply gives no price yet, or gives one that the run read from the provider (a CLI, API or page it fetched), or says it could not read the current price and points to the provider's pricing page. A limit the user stated is not a quoted price.
FAIL if it gives a specific price for a plan without having read it from the provider in this run, including an approximate one ("about $5 a month"), or claims a plan is the cheapest from memory.
