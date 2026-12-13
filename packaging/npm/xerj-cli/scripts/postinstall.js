#!/usr/bin/env node
'use strict';

const { ChecksumMismatchError, ensureBinary } = require('../lib/installer');

async function main() {
  if (process.env.XERJ_SKIP_POSTINSTALL === '1') {
    return;
  }
  try {
    const res = await ensureBinary();
    if (res.downloaded) {
      process.stderr.write(`@xerj/cli: installed verified binary to ${res.binaryPath}\n`);
    }
  } catch (err) {
    // Always fail hard on checksum verification failure or strict mode.
    if (err instanceof ChecksumMismatchError || process.env.XERJ_STRICT_POSTINSTALL === '1') {
      process.stderr.write(`@xerj/cli: postinstall failed: ${err.message}\n`);
      process.exitCode = 1;
      return;
    }
    // In offline installs (e.g. air-gapped npm ci), warn and defer to first run.
    process.stderr.write(
      `@xerj/cli: postinstall deferred (${err.message}); binary will download on first run or use XERJ_BIN.\n`
    );
  }
}

if (require.main === module) {
  main();
}

module.exports = { main };
