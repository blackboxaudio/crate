#!/usr/bin/env node
/**
 * Write `src-tauri/discogs.config.json` from `DISCOGS_CONSUMER_KEY` / `DISCOGS_CONSUMER_SECRET`.
 *
 * Used by CI mobile release builds for the same reason as write-cloud-config.mjs: Xcode and Gradle
 * strip shell env before `cargo`, so `build.rs` needs the values on disk. Desktop CI builds don't
 * need this; `build.rs` reads the environment directly.
 *
 * Never overwrites an existing file unless `--force` is passed, and exits 0 when the secrets are
 * absent, so forks still build (without Discogs importing).
 *
 * Usage: node scripts/write-discogs-config.mjs [--force]
 */
import { existsSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const outPath = resolve(repoRoot, 'src-tauri/discogs.config.json')

if (existsSync(outPath) && !process.argv.includes('--force')) {
	console.log(`[write-discogs-config] ${outPath} already exists; leaving it untouched (pass --force to overwrite)`)
	process.exit(0)
}

const consumer_key = process.env.DISCOGS_CONSUMER_KEY?.trim()
const consumer_secret = process.env.DISCOGS_CONSUMER_SECRET?.trim()
if (!consumer_key || !consumer_secret) {
	console.warn(
		'::warning::[write-discogs-config] DISCOGS_CONSUMER_KEY / DISCOGS_CONSUMER_SECRET not set — Discogs importing will not work in this build'
	)
	process.exit(0)
}

writeFileSync(outPath, `${JSON.stringify({ consumer_key, consumer_secret }, null, 2)}\n`)
console.log(`[write-discogs-config] wrote ${outPath}`)
