import { setNotice } from '../feedback'
import { t } from '../i18n'
import copy from '../locales/en'
import { renderMods, type CompanionMod, type CompanionStatus, type ModChange, type ModList } from '../mods'
import { esc } from '../ui'
import { saveConfig } from '../persistence'
import { el, isBusyProcess } from '../render'
import { state } from '../state'
import { type Page, views } from '../views'
import { invoke } from '@tauri-apps/api/core'
import { open } from '@tauri-apps/plugin-dialog'

function modsLocked(): boolean {
  return state.modsBusy || isBusyProcess() || state.stopping || state.runtimeBusy || state.updateInstalling
}

async function refreshMods(): Promise<void> {
  const id = ++state.modsRequest
  const root = state.config.paths.larpExe
  const extra = state.config.paths.modsDir
  try {
    const next = await invoke<ModList>('list_mods', { config: state.config })
    if (id !== state.modsRequest || root !== state.config.paths.larpExe || extra !== state.config.paths.modsDir) return
    state.mods = next
    if (state.tab === 'Mods') views.renderPane()
  } catch (error) {
    if (id === state.modsRequest && state.tab === 'Mods') setNotice(error, true)
  }
}

async function changeMods(action: () => Promise<unknown>): Promise<void> {
  if (modsLocked()) { views.renderPane(); return }
  state.modsBusy = true
  ++state.modsRequest
  const focusId = document.activeElement?.id
  if (state.tab === 'Mods') views.renderPane()
  try {
    await state.configQueue
    await action()
  } catch (error) {
    setNotice(error, true)
  } finally {
    state.modsBusy = false
    state.runtimeAuto?.settled()
    await refreshMods()
    if (state.tab === 'Mods' && focusId && document.activeElement === document.body) el(focusId)?.focus({ preventScroll: true })
  }
}

async function setMod(change: ModChange, enabled: boolean): Promise<void> {
  switch (change.kind) {
    case 'native': {
      const previous = state.config.launch.disableNativeMods
      state.config.launch.disableNativeMods = !enabled
      try { await saveConfig('Native mods') }
      catch (error) { state.config.launch.disableNativeMods = previous; throw error }
      break
    }
    case 'companion':
      await invoke('toggle_companion_mod', { id: change.id, autoLaunch: enabled })
      break
    case 'file':
      await invoke('toggle_mod', { config: state.config, path: change.path, enabled })
      break
    case 'vise':
      await invoke('toggle_vise', { config: state.config, enabled })
      break
    case 'plugin':
    case 'script':
      await invoke('toggle_vise_item', { config: state.config, kind: change.kind, name: change.name, enabled })
  }
}

async function chooseModFolder(clear: boolean): Promise<void> {
  const old = state.config.paths.modsDir
  const selected = clear ? '' : await open({ directory: true, multiple: false, defaultPath: old || undefined })
  if (typeof selected !== 'string') return
  state.config.paths.modsDir = selected ? await invoke<string>('check_mods_dir', { config: state.config, path: selected }) : ''
  try { await saveConfig('Extra mods folder') }
  catch (error) { state.config.paths.modsDir = old; throw error }
}

// Windows file pickers select either files or folders. Show that choice before
// opening the native dialog and confirm the exact launcher discovered inside.
function companionDialog(title: string, body: string, actions: [string, string][]): Promise<{ action: string; checked: boolean }> {
  const dialog = document.createElement('dialog')
  dialog.className = 'save-confirm companion-dialog'
  dialog.setAttribute('aria-labelledby', 'companion-dialog-heading')
  dialog.innerHTML = `<h2 id="companion-dialog-heading">${esc(title)}</h2>
    ${body}
    <form method="dialog" class="version-actions">
      <button class="btn sm" value="cancel" autofocus>${esc(t('Cancel'))}</button>
      ${actions.map(([value, label], i) => `<button class="btn sm${i ? '' : ' primary'}" value="${value}">${esc(label)}</button>`).join('')}
    </form>`
  document.body.append(dialog)
  return new Promise(resolve => {
    dialog.addEventListener('close', () => {
      dialog.remove()
      resolve({ action: dialog.returnValue, checked: !!dialog.querySelector<HTMLInputElement>('input')?.checked })
    }, { once: true })
    dialog.showModal()
  })
}

const pathLabel = (path: string) => `<bdi class="mod-path" dir="ltr">${esc(path)}</bdi>`
const bridgeOption = (label: string, checked: boolean) =>
  `<label><input type="checkbox"${checked ? ' checked' : ''}><span>${esc(label)}</span></label>`

async function addCompanion(): Promise<void> {
  const choice = await companionDialog(t(copy.addTool), `<p>${esc(t(copy.help))}</p>`, [
    ['file', t(copy.selectFile)], ['folder', t('Choose Folder')],
  ])
  if (choice.action !== 'file' && choice.action !== 'folder') return
  const path = await open(choice.action === 'folder' ? { directory: true, multiple: false } : {
    multiple: false, filters: [{ name: t(copy.selectTool), extensions: ['bat', 'cmd', 'exe'] }],
  })
  if (typeof path !== 'string') return
  const item = await invoke<CompanionMod>('inspect_companion_mod', { path })
  const bridge = item.bridge_source ? bridgeOption(t(copy.installCheck), true) + pathLabel(item.bridge_source) : ''
  const answer = await companionDialog(t(copy.confirm),
    `<p>${esc(t(copy.trusted))}</p>${pathLabel(item.launcher_path)}${bridge}`, [['add', t(copy.add)]])
  if (answer.action !== 'add') return
  await invoke('add_companion_mod', { path: item.launcher_path, installBridge: answer.checked })
  setNotice(t(copy.added, item.name))
}

async function addNative(): Promise<void> {
  const path = await open({ multiple: false, filters: [{ name: t(copy.nativeFilter), extensions: ['dll', 'asi'] }] })
  if (typeof path !== 'string') return
  const file = await invoke<string>('add_native_mod', { path })
  setNotice(path.split(/[\\/]/).pop()?.toLowerCase() === 'xinput1_4.dll' ? t(copy.renamed) : t(copy.nativeAdded, file))
}

async function removeCompanion(item: CompanionStatus): Promise<void> {
  const bridge = item.bridgeOwned ? bridgeOption(t(copy.deleteBridge), false) : ''
  const answer = await companionDialog(t(copy.remove, item.name),
    `<p>${esc(t(copy.keepFiles))}</p>${pathLabel(item.launcher_path)}${bridge}`, [['remove', t('Delete')]])
  if (answer.action !== 'remove') return
  await invoke('remove_companion_mod', { id: item.id, removeBridge: answer.checked })
  setNotice(t(copy.removed, item.name))
}

function renderModsPage(): string {
  const playing = state.process?.active && state.process.kind === 'play' && !state.stopping && !state.modsBusy
  return renderMods(state.mods, state.config.paths.modsDir, state.config.launch.disableNativeMods, modsLocked(), playing)
}

function wireModKeys(): void {
  for (const row of document.querySelectorAll<HTMLElement>('.mods-page .mod-row')) {
    row.onkeydown = event => {
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight' || event.key === 'Enter') {
        event.preventDefault()
        row.querySelector('input')?.click()
      } else if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
        event.preventDefault()
        const controls = [...document.querySelectorAll<HTMLInputElement>('.mods-page [data-mod]:enabled')]
        const index = controls.indexOf(event.target as HTMLInputElement)
        controls[(index + (event.key === 'ArrowUp' ? -1 : 1) + controls.length) % controls.length]?.focus()
      }
    }
  }
}

const modsPage: Page = {
  render: renderModsPage, restoreFocus: true, mounted: wireModKeys,
}

async function runModAction(name: string, triggerBtn?: HTMLButtonElement): Promise<void> {
  switch (name) {
    case 'mods-add-native':
      return changeMods(addNative)
    case 'mods-add-companion':
      return changeMods(addCompanion)
    case 'mods-move':
      return changeMods(async () => {
        await invoke('move_root_xinput')
        setNotice(t(copy.moved))
      })
    case 'mods-bridge':
    case 'mods-folder':
    case 'mods-launch':
    case 'mods-remove': {
      const id = triggerBtn?.dataset.id
      const item = state.mods?.companions.find(entry => entry.id === id)
      if (!item) return refreshMods()
      if (name === 'mods-folder') {
        await invoke('open_companion_folder', { id })
      } else if (name === 'mods-launch') {
        await invoke('launch_companion_mod', { id })
        setNotice(t(copy.launchSent, item.name))
      } else if (name === 'mods-remove') {
        await changeMods(() => removeCompanion(item))
      } else {
        await changeMods(async () => {
          await invoke('install_companion_bridge', { id })
          setNotice(t(copy.installed))
        })
      }
      break
    }
    case 'mods-refresh':
      await refreshMods()
      break
    case 'mods-open':
      await invoke('open_mods_folder', { config: state.config, kind: triggerBtn?.dataset.folder })
      break
    case 'mods-clear':
    case 'mods-browse':
      await changeMods(() => chooseModFolder(name === 'mods-clear'))
      break
  }
}

export { changeMods, modsPage, refreshMods, runModAction, setMod }
