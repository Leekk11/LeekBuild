import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'

test('Leek Build OTA updates are pinned strictly to leekbuild.site with zero legacy domains', () => {
  const updates = readFileSync(new URL('../src/updates.ts', import.meta.url), 'utf8')
  const mainTs = readFileSync(new URL('../src/main.ts', import.meta.url), 'utf8')
  const shellTs = readFileSync(new URL('../src/shell.ts', import.meta.url), 'utf8')
  const updaterRs = readFileSync(new URL('../src-tauri/src/updater.rs', import.meta.url), 'utf8')

  for (const src of [updates, mainTs, shellTs, updaterRs]) {
    assert.doesNotMatch(src, /git\.gtahub\.st|vodka\.build|skuza-oss|fluxer\.gg|ko-fi\.com|api\.github\.com/i)
  }
  assert.match(updaterRs, /https:\/\/leekbuild\.site\/updates\/latest\.json/)
  assert.match(updaterRs, /https:\/\/leekbuild\.site\//)
  assert.match(updates, /check_update/)
  assert.match(updates, /install_update/)
  assert.match(updates, /larpExe:\s*state\.config\.paths\.larpExe/)
  assert.match(updaterRs, /"native"/)
})
