import { invoke } from '@tauri-apps/api/core'
import { setNotice } from './feedback'
import { t } from './i18n'
import { el, formatBytes, tx } from './render'
import { state } from './state'
import { type UpdateInfo } from './types'
import { esc } from './ui'

let updateDismissed = false

function updateMenu(): string {
  if (state.boot.platform?.updateMode === 'offline') return '<span class="rail-update-btn">' + tx('Offline build · Auto-updates disabled') + '</span>'
  return `<button type="button" class="rail-update-btn" id="rail-update-btn" popovertarget="update-menu"
      aria-label="${tx('Leek Build version')}"></button>
    <div class="action-menu" popover id="update-menu" role="group" aria-label="${tx('Leek Build version')}">
      <p id="update-menu-current">${tx('Installed v{0}', state.boot.appVersion)}</p>
      <p id="update-menu-status">leekbuild.site</p>
      <button type="button" class="btn sm" id="menu-check" data-action="check-update">${tx('Check for updates')}</button>
      <button type="button" class="btn sm primary" id="menu-install" data-action="review-update" hidden></button>
    </div>`
}

export function positionUpdateMenu(): void {
  const menu = el('update-menu')
  const trigger = el('rail-update-btn')
  if (!menu?.matches(':popover-open') || !trigger) return
  const anchor = trigger.getBoundingClientRect()
  const { width, height } = menu.getBoundingClientRect()
  const margin = 12
  const gap = 6
  const left = document.documentElement.dir === 'rtl' ? anchor.right - width : anchor.left
  const above = anchor.top - height - gap
  const below = anchor.bottom + gap
  const top = above >= margin || anchor.top > window.innerHeight - anchor.bottom ? above : below
  menu.style.left = Math.max(margin, Math.min(left, window.innerWidth - width - margin)) + 'px'
  menu.style.top = Math.max(margin, Math.min(top, window.innerHeight - height - margin)) + 'px'
}

function drawUpdateUi(): void {
  const version = state.boot.appVersion
  const info = state.updateInfo
  const available = !!info?.updateAvailable
  const rail = el<HTMLButtonElement>('rail-update-btn')
  if (rail) {
    rail.disabled = state.updateInstalling
    rail.classList.toggle('has-update', available)
    const label = state.updateChecking
      ? t('Checking…')
      : available
        ? `v${info!.latestVersion}`
        : 'leekbuild.site'
    rail.innerHTML = `<bdi dir="ltr" class="rail-update-ver">v${esc(version)}</bdi><span class="rail-update-label">${esc(label)}</span>`
    rail.title = available ? `Leek Build v${version} → v${info!.latestVersion}` : `Leek Build v${version} · leekbuild.site`
    rail.setAttribute('aria-label', rail.title)
  }

  const statusEl = el('update-menu-status')
  if (statusEl) {
    statusEl.textContent = state.updateChecking
      ? t('Checking…')
      : available
        ? `${info!.releaseName}${info!.assetSize ? ` · ${formatBytes(info!.assetSize)}` : ''}`
        : info
          ? t('Up to date')
          : 'OTA · leekbuild.site'
  }
  const checkBtn = el<HTMLButtonElement>('menu-check')
  if (checkBtn) checkBtn.disabled = state.updateChecking || state.updateInstalling
  const installBtn = el<HTMLButtonElement>('menu-install')
  if (installBtn) {
    installBtn.hidden = !available
    installBtn.disabled = state.updateInstalling
    if (available) installBtn.textContent = `Установить v${info!.latestVersion}`
  }

  const progress = el('update-progress')
  if (progress) {
    const p = state.updateProgress
    progress.hidden = !state.updateInstalling || !p
    if (state.updateInstalling && p) {
      const pct = p.total && p.total > 0 ? ` (${Math.min(100, Math.round((p.bytes / p.total) * 100))}%)` : ''
      progress.textContent = `${p.message}${pct}`
    }
  }

  const banner = el('update-banner')
  if (banner) {
    banner.hidden = !available || updateDismissed || state.updateInstalling
    if (!banner.hidden && info) {
      banner.innerHTML = `
        <span><strong>${esc(info.releaseName)}</strong>${info.notes ? ` — ${esc(info.notes)}` : ''}</span>
        <span class="update-banner-actions">
          <button type="button" class="btn sm primary" data-action="review-update">Обновить до v${esc(info.latestVersion)}</button>
          <button type="button" class="btn sm ghost" data-action="dismiss-update">${tx('Dismiss')}</button>
        </span>`
    }
  }
}

function dismissUpdate(): void {
  updateDismissed = true
  drawUpdateUi()
}

async function checkForUpdates(manual: boolean): Promise<void> {
  if (state.boot.platform?.updateMode === 'offline') return
  if (state.updateChecking || state.updateInstalling) return
  state.updateChecking = true
  drawUpdateUi()
  try {
    const info = await invoke<UpdateInfo>('check_update')
    state.updateInfo = info
    if (manual) updateDismissed = false
    if (manual && !info.updateAvailable) {
      setNotice(`Установлена актуальная версия Leek Build v${info.currentVersion}.`)
    }
  } catch (error) {
    if (manual) {
      setNotice(`Не удалось проверить обновления на leekbuild.site: ${String(error)}`, true)
    }
  } finally {
    state.updateChecking = false
    drawUpdateUi()
  }
}

function guardRepeat(event: KeyboardEvent): void {
  if (event.repeat && (event.key === 'Enter' || event.key === ' ')) event.preventDefault()
}

function showUpdate(): void {
  if (state.updateInstalling || !state.updateInfo?.updateAvailable) return
  void installUpdate()
}

async function installUpdate(): Promise<void> {
  if (state.updateInstalling || !state.updateInfo?.updateAvailable) return
  setUpdateEditingLocked(true)
  state.updateProgress = { stage: 'checking', message: 'Подготовка обновления…', bytes: 0, total: null }
  drawUpdateUi()
  try {
    await invoke<UpdateInfo>('install_update', {
      larpExe: state.config.paths.larpExe,
      version: state.updateInfo.latestVersion,
    })
  } catch (error) {
    setUpdateEditingLocked(false)
    state.updateProgress = undefined
    setNotice(`Ошибка обновления: ${String(error)}`, true)
    drawUpdateUi()
  }
}

async function showPreviousVersions(): Promise<void> {}

function setUpdateEditingLocked(locked: boolean): void {
  state.updateInstalling = locked
  if (locked) {
    state.updateRevision++
    state.cacheEdit = undefined
    const cache = el<HTMLInputElement>('path-cacheDir')
    if (cache) cache.value = cache.title = state.config.paths.cacheDir
    state.capturingBind = null
  }
  for (const region of document.querySelectorAll<HTMLElement>('.rail, .page-head, #pane, .actionbar, #palette-drawer')) {
    region.inert = locked
  }
}

function updateLocksClose(): boolean {
  return state.updateInstalling
}

export { checkForUpdates, dismissUpdate, drawUpdateUi, guardRepeat, setUpdateEditingLocked, showPreviousVersions, showUpdate, updateLocksClose, updateMenu }
