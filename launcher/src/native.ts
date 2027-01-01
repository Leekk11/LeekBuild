import { invoke } from '@tauri-apps/api/core'
import { pathsReady } from './controls'
import { setNotice } from './feedback'
import { t } from './i18n'
import { el, isBusyProcess, tx } from './render'
import { state } from './state'
import { esc } from './ui'

interface NativeStatus {
  missing: string[]
  pack: boolean
  pipelines: boolean
  prepared: boolean
  preparedBalanced?: boolean
  preparedFast?: boolean
  preparing: boolean
}

let current: { key: string, status?: NativeStatus, failed?: boolean } | undefined
let stopping = false
let request = 0
let timer: number | undefined

const PREPARE_MODES: Array<{ id: 'fast' | 'balanced' | 'full', label: string }> = [
  { id: 'fast', label: 'Fast · 2–3 min' },
  { id: 'balanced', label: 'Balanced' },
  { id: 'full', label: 'Full' },
]

function prepareModeHint(mode: 'fast' | 'balanced' | 'full'): string {
  if (mode === 'fast') return t('Compiles only critical compute pipelines before play (~2–3 min); the rest finishes in the background after you exit.')
  if (mode === 'balanced') return t('Compiles compute plus the first 25% of graphics pipelines before play; the rest finishes in the background.')
  return t('Compiles all Native pipelines before play for the smoothest first session (~15–20 min).')
}

function nativeSummary(status: NativeStatus, mode: 'fast' | 'balanced' | 'full'): string {
  if (status.missing.length) return t('Missing Native files: {0}', status.missing.join(', '))
  if (status.preparing) return t('Preparing Native shaders in the background')
  if (!status.pack) return t('Shader pack will be built on first launch.')
  if (!status.pipelines) return t('Pipelines will be collected during play.')
  if (status.prepared) return t('Native shaders prepared')
  if (mode === 'fast' && status.preparedFast) return t('Fast start ready · remaining pipelines finish in the background')
  if (mode === 'balanced' && status.preparedBalanced) return t('Balanced start ready · remaining pipelines finish in the background')
  return t('Pipelines will be prepared on launch.')
}

function nativePanel(status: NativeStatus, busy: boolean): string {
  const mode = state.config.launch.prepareMode ?? 'full'
  const file = (name: string, present: boolean) =>
    '<span class="native-file' + (present ? ' ready' : '') + '"><bdi>' + name + '</bdi> · ' +
    (present ? tx('Ready') : tx('Missing')) + '</span>'
  const modeReady = status.prepared ||
    (mode === 'fast' && !!status.preparedFast) ||
    (mode === 'balanced' && !!status.preparedBalanced)
  const action = status.preparing ? 'stop-native' : modeReady ? 'rebuild-native' : 'prepare-native'
  const caption = status.preparing ? (stopping ? t('Stopping…') : t('Stop'))
    : modeReady ? t('Rebuild shaders') : t('Prepare shaders')
  const disabled = busy || stopping || (!status.preparing && (!pathsReady('shaders', state.pathStates) || !!status.missing.length))
  const modeDisabled = busy || stopping || status.preparing
  const button = (key: string, text: string) => '<button type="button" class="btn sm" data-action="' + key +
    '"' + (disabled ? ' disabled' : '') + '>' + esc(text) + '</button>'
  const modeButtons = PREPARE_MODES.map(item =>
    '<button type="button" class="seg-btn" role="radio" aria-checked="' + (mode === item.id ? 'true' : 'false') +
    '" data-action="native-prepare-mode" data-mode="' + item.id + '"' + (modeDisabled ? ' disabled' : '') + '>' +
    esc(t(item.label)) + '</button>'
  ).join('')
  return '<div class="native-top"><div class="native-state"><span role="status">' + esc(nativeSummary(status, mode)) + '</span>' +
    '<div class="native-files">' + file('render.pack', status.pack) + file('render.pipelines', status.pipelines) + '</div></div>' +
    '<div class="native-actions">' + button(action, caption) +
    (action === 'prepare-native' && status.pack ? button('rebuild-native', t('Rebuild shaders')) : '') + '</div></div>' +
    '<div class="native-mode-row"><div class="native-mode-bar"><span class="native-mode-label">' + tx('Startup preparation') + '</span>' +
    '<div class="segmented native-mode-seg" role="radiogroup" aria-label="' + esc(t('Startup preparation')) + '">' + modeButtons + '</div></div>' +
    '<p class="native-mode-hint">' + esc(prepareModeHint(mode)) + '</p></div>'
}

// Paths can change during an asynchronous probe. Never publish results for an
// earlier install, and keep the buttons mounted while nothing has changed.
export function syncNativePanel(force = false): void {
  const host = el('native-shaders')
  if (!host) return
  const busy = isBusyProcess() || state.stopping || state.runtimeBusy || !!state.runtimeAuto?.active ||
    state.updateInstalling || !!state.setupBusy || state.modsBusy || state.editingProfile
  for (const button of document.querySelectorAll<HTMLButtonElement>('#row-engine button')) {
    button.disabled = isBusyProcess() || stopping || state.stopping || state.updateInstalling
  }
  host.hidden = state.config.launch.engine !== 'native'
  if (host.hidden) {
    current = undefined
    window.clearTimeout(timer)
    request++
    return
  }
  const { larpExe, cacheDir } = state.config.paths
  const key = JSON.stringify([larpExe, cacheDir])
  if (current?.key !== key || force) {
    if (current?.key !== key) current = { key }
    const serial = ++request
    window.clearTimeout(timer)
    void invoke<NativeStatus>('native_status', { larpExe, cacheDir }).then(status => {
      if (serial === request) current = { key, status }
    }, () => {
      if (serial === request) current = { key, failed: true }
    }).then(() => {
      if (serial !== request) return
      syncNativePanel()
      if (serial === request && el('native-shaders') && state.config.launch.engine === 'native') {
        timer = window.setTimeout(() => syncNativePanel(true), current?.status?.preparing ? 1500 : 5000)
      }
    })
  }
  const html = current.status ? nativePanel(current.status, busy) : current.failed ? tx('Check the Leek Build core in Settings → Launcher → Folders.') : tx('Checking…')
  if (host.dataset.content !== html) {
    host.innerHTML = html
    host.dataset.content = html
  }
}

export async function stopNativePreparation(): Promise<void> {
  if (stopping || isBusyProcess() || !current?.status?.preparing) return
  stopping = true
  syncNativePanel()
  try {
    await invoke('stop_native_preparation', { larpExe: state.config.paths.larpExe })
  } catch (error) {
    setNotice(error, true)
  } finally {
    stopping = false
    syncNativePanel(true)
  }
}
