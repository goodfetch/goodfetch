// The sample's own Jest configuration: Jest's native ES modules, the sample
// alone and Node's type stripping, with no plugin of Goodfetch's.
export default {
  testMatch: ["<rootDir>/sample.jest.ts"],
  extensionsToTreatAsEsm: [".ts"],
  moduleFileExtensions: ["ts", "js", "mjs", "json"],
  transform: { "\\.ts$": "<rootDir>/strip-types.mjs" },
};
