#!/usr/bin/env node
// The `goodfetch-foxhound` bin of `@goodfetch/foxhound` (ADR 0090).
import { runProductBin } from "@goodfetch/collie-client/runtime";
import { foxhound } from "./product.ts";

runProductBin(foxhound);
