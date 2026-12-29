import { icons } from './controls'
import { t } from './i18n'
import copy from './locales/en'
import { esc, renderSwitch } from './ui'

type ModFile = { name: string; enabled: boolean; conflict: boolean }
type NativeMod = ModFile & { path: string; folder: string; shadowed: boolean; viaViceHook: boolean }
type Vise = {
  enabled: boolean; canToggle: boolean; pluginsDir: string; scriptsDir: string
  watch: boolean; plugins: ModFile[]; scripts: ModFile[]
}
export interface CompanionMod {
  id: string; name: string; launcher_path: string; auto_launch: boolean; bridge_source: string | null
}
export interface CompanionStatus extends CompanionMod {
  bridgeInstalled: boolean; bridgeOwned: boolean; bridgeInactive: boolean
}
export interface ModList {
  companions: CompanionStatus[]
  rootXinput: boolean
  folders: { path: string; exists: boolean; default: boolean; fromEnv: boolean }[]
  mods: NativeMod[]
  noMods: boolean
  warnings: string[]
  vise: Vise | null
}

// Each row is bound to the exact file shown. A rescan or reordering never
// retargets a click to another file at the same position.
export type ModChange =
  | { kind: 'native' | 'vise' }
  | { kind: 'file'; path: string }
  | { kind: 'companion'; id: string }
  | { kind: 'plugin' | 'script'; name: string }

export function renderMods(list: ModList | undefined, extra: string, nativeOff: boolean, busy: boolean, playing = false) {
  const refresh = `<button type="button" class="btn" id="mods-refresh" data-action="mods-refresh">${icons.refresh}${esc(t('Refresh'))}</button>`
  if (!list) return refresh
  const openButton = (kind: string, label: string, style = '') =>
    `<button type="button" class="btn ${style}" data-action="mods-open" data-folder="${kind}" id="mods-open-${kind}">${icons.folder}${esc(label)}</button>`
  function folder(kind: string, path: string, title: string) {
    return `<div class="mod-folder">
      <div><strong>${esc(title)}</strong><bdi class="mod-path" dir="ltr">${esc(path)}</bdi></div>
      ${openButton(kind, t('Open folder'), 'ghost')}
    </div>`
  }
  function row(label: string, change: ModChange, checked: boolean, note = '', locked = false) {
    const key = encodeURIComponent(JSON.stringify(change))
    const path = change.kind === 'file' ? change.path : ''
    return `<label class="mod-row"${path ? ` title="${esc(path)}"` : ''}><span><bdi>${esc(label)}</bdi>${note ? `<small>${esc(note)}</small>` : ''}</span>
      ${renderSwitch('mod', key, label, checked, busy || locked)}</label>`
  }
  const disabled = nativeOff || list.noMods
  const paused = t('Inactive')
  const conflict = t('File conflict')
  const native = list.folders.map(dir => {
    const kind = dir.default ? 'default' : 'extra'
    const title = dir.fromEnv ? 'LARP_MODS_DIR' : dir.default ? t('Mods folder') : t('Extra mods folder')
    const files = list.mods.filter(file => file.folder === dir.path)
    // The side panel opens the default folder, so its files need no heading.
    return (dir.default ? '' : folder(kind, dir.path, title)) + files.map(file => {
      const note = file.conflict ? conflict : file.shadowed ? t('Duplicate name') : disabled ? paused : file.viaViceHook ? 'ViceHook' : ''
      return row(file.name, { kind: 'file', path: file.path }, file.enabled, note, file.conflict)
    }).join('')
  }).join('')
  const vise = list.vise
  function group(kind: 'plugin' | 'script', path: string, files: ModFile[]) {
    const title = kind === 'plugin' ? t('Plugins') : t('Scripts')
    const inactive = !vise?.enabled || (kind === 'script' &&
      !vise.plugins.some(file => file.enabled && file.name.toLowerCase() === 'vise-luau.asi'))
    return folder(kind + 's', path, title) + files.map(file =>
      row(file.name, { kind, name: file.name }, file.enabled, file.conflict ? conflict : inactive ? paused : '', file.conflict),
    ).join('')
  }
  const visePanel = vise ? `
    <section class="mod-group">
      ${row('VISE', { kind: 'vise' }, vise.enabled, vise.canToggle ? '' : t('Check the VISE installation.'), !vise.canToggle)}
      ${group('plugin', vise.pluginsDir, vise.plugins)}
      ${group('script', vise.scriptsDir, vise.scripts)}
      ${vise.scripts.length ? `<p class="mod-note">${esc(t('Scripts require vise-luau.asi.'))} ${vise.watch ? '' : esc(t('Live reload is off.'))}</p>` : ''}
    </section>` : ''
  const lock = busy ? ' disabled' : ''
  const companionRows = (list.companions ?? []).map(item => {
    const button = (action: string, label: string, icon = '', style = '', locked = busy) =>
      `<button type="button" class="btn sm ${style}" id="mods-${action}-${esc(item.id)}" data-action="mods-${action}" data-id="${esc(item.id)}"${locked ? ' disabled' : ''}>${icon}${esc(label)}</button>`
    const inactive = item.bridgeInactive || disabled
    const status = item.bridgeInstalled
      ? `<span class="bridge-badge${inactive ? ' inactive' : ''}">${esc(t(inactive ? copy.inactive : copy.installed))}</span>`
      : item.bridge_source ? '' : `<small class="mod-path">${esc(t(copy.noBridge))}</small>`
    return `<article class="companion-item">
      <div><strong><bdi>${esc(item.name)}</bdi></strong><bdi class="mod-path" dir="ltr">${esc(item.launcher_path)}</bdi></div>
      <div class="mod-buttons">${status}
        ${item.bridge_source && (!item.bridgeInstalled || item.bridgeOwned) ? button('bridge', t(item.bridgeInstalled ? copy.update : copy.install), '', 'ghost') : ''}
      </div>
      ${row(t(copy.auto), { kind: 'companion', id: item.id }, item.auto_launch, disabled && item.auto_launch ? paused : '')}
      <div class="mod-buttons">
        ${button('launch', t(copy.launch), icons.play, 'primary', busy && !playing)}
        ${button('folder', t('Folder'), icons.folder, 'ghost', false)}
        ${button('remove', t('Delete'), icons.trash, 'ghost')}
      </div>
    </article>`
  }).join('')
  const companions = `<section class="companion-panel" aria-labelledby="companion-title">
    <div class="mod-head">
      <div><h2 id="companion-title">${esc(t(copy.title))}</h2>
        <p>${esc(t(disabled ? copy.noAuto : copy.help))}</p></div>
      <button type="button" class="btn sm" id="mods-add-companion" data-action="mods-add-companion"${lock}>${icons.mods}${esc(t(copy.addTool))}</button>
    </div>
    ${companionRows}
  </section>`
  const rootWarning = list.rootXinput ? `<div class="mod-warning mod-head" role="alert">
    <p>${esc(t(copy.rootWarning))}</p>
    <button type="button" class="btn sm" id="mods-move" data-action="mods-move"${lock}>${esc(t(copy.move))}</button>
  </div>` : ''
  const on = list.mods.filter(file => file.enabled && !file.conflict && !file.shadowed).length
  return `<div class="mods-page">
    <div class="page-head">
      <div><h1>${esc(!list.mods.length ? t('No native mods found.') : disabled ? t('Mods are off') : t('{0} of {1} mods are on', on, list.mods.length))}</h1>
        <p>${esc(t('Changes apply the next time you play.'))}</p></div>
      ${row(t('Native mods'), { kind: 'native' }, !disabled, list.noMods ? 'LARP_NO_MODS=1' : '', list.noMods)}
    </div>
    <div class="page-cols"><div class="page-main mod-list">
    ${busy ? `<p class="callout" role="status">${esc(t('Stop the current operation before changing mods.'))}</p>` : ''}
    ${rootWarning}
    ${list.warnings.length ? `<details class="mod-warning"><summary>${esc(t('Check your mod folders.'))}</summary>
      ${list.warnings.map(warning => `<bdi class="mod-path">${esc(warning)}</bdi>`).join('')}</details>` : ''}
    <section class="mod-group${disabled ? ' is-off' : ''}">
      ${list.folders.length ? native : `<p class="mod-note">${esc(t('Check the game folder and Leek Build core in Settings → Launcher → Folders.'))}</p>`}
    </section>
    ${companions}
    ${visePanel}
    <div class="mod-folder extra-folder">
      <div><strong>${esc(t('Extra mods folder'))}</strong>
        <p>${esc(t('Optional. Mods here load first.'))}</p>
        ${extra && !list.folders.some(f => f.path === extra) ? `<bdi class="mod-path" dir="ltr">${esc(extra)}</bdi>` : ''}
      </div>
      <div class="mod-buttons">
        ${extra ? `<button type="button" id="mods-clear" class="btn ghost" data-action="mods-clear" ${busy ? 'disabled' : ''}>${esc(t('Clear'))}</button>` : ''}
        <button type="button" id="mods-browse" class="btn" data-action="mods-browse" ${busy ? 'disabled' : ''}>${esc(t('Browse'))}</button>
      </div>
    </div>
    <div class="mod-folder"><p>${esc(t('Check Logs for mods that failed to load.'))}</p>
      <button type="button" class="btn" data-tab="Logs">${esc(t('Logs'))}</button></div>
    </div>
    <aside class="side-card">
      <h2>${esc(t('Add a mod'))}</h2>
      <p>${esc(t(copy.nativeHelp))}</p>
      <button type="button" class="btn primary" id="mods-add-native" data-action="mods-add-native"${lock}>${icons.mods}${esc(t('Add a mod'))}</button>
      ${list.folders.some(dir => dir.default) ? openButton('default', t('Open mods folder')) : ''}
      ${refresh}
    </aside></div>
  </div>`
}
