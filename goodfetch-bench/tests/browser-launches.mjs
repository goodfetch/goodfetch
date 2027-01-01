// Preload only in an isolated adapter process. The child_process channel
// observes asynchronous launches, excluding the synchronous --version probe.
import { subscribe } from "node:diagnostics_channel";
import { readFileSync, readdirSync, realpathSync, writeFileSync } from "node:fs";

import { readProcessIdentity } from "../scaffolds/node/runtime.mjs";

function recordTree(pid, identities) {
  const identity = readProcessIdentity(pid);
  if (!identity?.start_time_ticks) return;
  identities.set(pid, identity);
  const tasks = `/proc/${pid}/task`;
  try {
    for (const task of readdirSync(tasks)) {
      const children = readFileSync(`${tasks}/${task}/children`, "utf8").trim();
      if (!children) continue;
      for (const child of children.split(" ")) recordTree(Number(child), identities);
    }
  } catch (error) {
    // A short-lived task can disappear between listing and reading.
    if (error.code !== "ENOENT" && error.code !== "ESRCH") throw error;
  }
}

const launches = [];
subscribe("child_process", ({ process: child }) => {
  launches.push({ child, identities: new Map() });
});

// Stagehand connects to Chrome's debugging port before it can visit a page.
// Snapshot its live descendants on that event, even for an expired job.
subscribe("net.client.socket", ({ socket }) => {
  socket.once("connect", () => {
    const launch = launches.find(
      ({ child }) =>
        child.spawnfile === process.env.CHROME_BIN &&
        child.spawnargs.includes(`--remote-debugging-port=${socket.remotePort}`),
    );
    if (!launch) return;
    const flag = "--user-data-dir=";
    const profile = launch.child.spawnargs.find((arg) => arg.startsWith(flag));
    if (profile) launch.profile = realpathSync(profile.slice(flag.length));
    if (process.platform === "linux") recordTree(launch.child.pid, launch.identities);
  });
});

process.once("exit", () => {
  const records = launches.map(({ child, profile, identities }) => ({
    executable: child.spawnfile,
    pid: child.pid,
    exitCode: child.exitCode,
    signal: child.signalCode,
    profile,
    identities: [...identities.values()],
  }));
  writeFileSync(`launches-${process.pid}.json`, JSON.stringify(records));
});
