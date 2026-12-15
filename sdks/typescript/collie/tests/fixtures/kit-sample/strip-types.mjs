// Jest's transform for the sample's TypeScript: Node's own type stripping,
// which also runs the SDK's sources, so Jest needs no compiler of its own.
import { stripTypeScriptTypes } from "node:module";

export default {
  process(source) {
    return { code: stripTypeScriptTypes(source) };
  },
};
