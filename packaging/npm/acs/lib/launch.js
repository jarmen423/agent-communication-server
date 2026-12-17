"use strict";
// Run one native binary with this process's arguments, standard streams,
// exit status and signals. The files in bin/ are one-line callers of this.

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const { binaryPath } = require("./platform.js");

// Signals a supervisor sends to this process alone: pass them on, or the
// binary would outlive its wrapper. Ctrl-C is different: the terminal
// already delivers SIGINT to the binary, so forwarding it would count twice.
const FORWARDED = ["SIGTERM", "SIGHUP", "SIGQUIT"];

function fail(message) {
  process.stderr.write(`acs (npm): ${message}\n`);
  process.exit(1);
}

module.exports = function launch(name) {
  let binary;
  try {
    binary = binaryPath(name);
  } catch (error) {
    fail(error.message);
  }
  if (process.platform !== "win32") {
    try {
      fs.accessSync(binary, fs.constants.X_OK);
    } catch {
      try {
        fs.chmodSync(binary, 0o755); // an installer that dropped the mode
      } catch {
        // spawn reports the real problem below
      }
    }
  }
  // Signal handling first, then the binary. Once the binary runs, a Ctrl-C
  // to the group can come at any moment, and before the handler exists it
  // would end this process (status -2) instead of being left to the binary.
  // Node runs signal listeners from the event loop, so one that fires for a
  // signal sent in between still finds `child` set.
  let child;
  for (const signal of FORWARDED) {
    process.on(signal, () => child.kill(signal));
  }
  process.on("SIGINT", () => {}); // stay alive to report the binary's exit status
  child = spawn(binary, process.argv.slice(2), { stdio: "inherit" });
  child.on("error", (error) => fail(`cannot run ${binary}: ${error.message}`));
  child.on("exit", (code, signal) => {
    if (signal) {
      // End the way the binary did, so a shell or supervisor sees the signal.
      process.removeAllListeners(signal);
      process.kill(process.pid, signal);
      return;
    }
    process.exit(code === null ? 1 : code);
  });
};
