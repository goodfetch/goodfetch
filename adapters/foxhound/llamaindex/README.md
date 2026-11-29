# `goodfetch-foxhound-llamaindex`

LlamaIndex dataset reader (`FoxhoundReader`) for Foxhound crawl Datasets (ADRs 0070 and 0095).

Reads committed Records lazily through `open_crawl_run` without taking a writer lock.
There is no TypeScript LlamaIndex package (LlamaIndex.TS is archived).
