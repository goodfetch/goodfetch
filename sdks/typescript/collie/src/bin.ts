#!/usr/bin/env node
// The `goodfetch-collie` bin of `@goodfetch/collie` (ADR 0090).
import { runProductBin } from "@goodfetch/collie-client/runtime";
import { collie } from "./product.ts";

runProductBin(collie);
