#!/usr/bin/env node
'use strict';

const { spawn } = require('node:child_process');
const { ensureBinary } = require('../lib/installer');

async function main() {
  let binaryPath;
  try {
    ({ binaryPath } = await ensureBinary());
  } catch (err) {
    process.stderr.write(`xerj: failed to prepare binary: ${err.message}\n`);
    process.exit(1);
  }

  const child = spawn(binaryPath, process.argv.slice(2), {
    stdio: 'inherit',
    env: process.env,
  });

  const forward = (sig) => {
    if (!child.killed) {
      try {
        child.kill(sig);
      } catch (_) {
        // Ignore if child already exited.
      }
    }
  };
  process.on('SIGINT', () => forward('SIGINT'));
  process.on('SIGTERM', () => forward('SIGTERM'));

  child.on('error', (err) => {
    process.stderr.write(`xerj: failed to execute ${binaryPath}: ${err.message}\n`);
    process.exit(1);
  });

  child.on('exit', (code, signal) => {
    if (signal) {
      process.kill(process.pid, signal);
    } else {
      process.exit(code === null ? 1 : code);
    }
  });
}

if (require.main === module) {
  main();
}

module.exports = { main };
