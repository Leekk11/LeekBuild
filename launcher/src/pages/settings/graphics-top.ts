import type { ConfigFit } from '../../budget'
import { graphicsPresets, matchesPreset, presetHistory } from '../../graphics-presets'
import { t } from '../../i18n'
import { compactGpuName, displayChoice, el, formatBytes, formatChoiceLabel, formatSliderReadout, replaceContent, settingValue, tx } from '../../render'
import { state } from '../../state'
import { esc } from '../../ui'
import { renderFitHint } from '../../vram-fit'
import { settingCopy } from './copy'

const customHint = 'Your own mix of the settings below.'

function verdict(fit: ConfigFit, preset?: string): string {
  if (!fit.budget_gb) return t('Quality preset')
  const gpu = compactGpuName(state.hardware?.gpu)
  if (fit.verdict === 'over') {
    return preset ? t('{0} needs more VRAM than your {1} has', preset, gpu) : t('Your mix needs more VRAM than your {0} has', gpu)
  }
  // Compute advice also makes the verdict tight, without any shortage of memory.
  if (fit.reasons.some(reason => !reason.params.length)) {
    return preset ? t('{0} only just fits your {1}', preset, gpu) : t('Your mix only just fits your {0}', gpu)
  }
  return preset ? t('{0} fits your {1}', preset, gpu) : t('Your mix fits your {0}', gpu)
}

export function renderGraphicsTop(fit: ConfigFit): string {
  const presets = graphicsPresets()
  const current = presets.find(matchesPreset)
  const history = presetHistory(current?.id)
  const entry = current ?? presets.find(item => item.id === history?.id) ?? presets.find(item => item.id === 'balanced')!
  const pending = state.hardwarePending || !state.settingsLoaded
  const art = (id: string) => `<canvas width="264" height="264" data-art="${id}" aria-hidden="true"></canvas>`
  const hint = renderFitHint(fit) + (history?.undo && !history.undo.launch.console
    ? `<button type="button" class="link-btn" id="undo-preset" data-action="undo-preset">${tx('Undo')}</button>` : '')
  const hw = state.hardware
  const hwSpec = [
    hw?.gpu ? compactGpuName(hw.gpu) : '',
    hw?.vramBytes ? `${formatBytes(hw.vramBytes)} VRAM` : '',
    hw?.logicalCores ? `${hw.logicalCores}T CPU` : '',
  ].filter(Boolean).join(' · ')
  const appVer = state.boot?.appVersion || '1.2.0'
  const lowVramCard = (hw?.vramBytes ?? 0) > 0 && (hw?.vramBytes ?? 0) < 8.5 * 2 ** 30
  return `<div class="verdict lb-hero">
      <div class="lb-hero-grid" aria-hidden="true"></div>
      <svg class="lb-hero-leek" viewBox="0 0 260 140" fill="none" aria-hidden="true">
        <g opacity="0.9">
          <path d="M98 118c-8 6-14 11-18 17M105 122c-6 7-10 12-12 18M94 112c-9 4-15 7-21 10" stroke="var(--fg-muted)" stroke-width="2" stroke-linecap="round" opacity="0.45"/>
          <path d="M136 80c1-27 8-51 23-69 5 19 6 40 2 60z" fill="var(--accent)" fill-opacity="0.22" stroke="var(--accent)" stroke-opacity="0.45" stroke-width="1.4"/>
          <path d="M148 88c24-2 48-10 70-28-20-4-42-2-62 9z" fill="var(--accent)" fill-opacity="0.18" stroke="var(--accent)" stroke-opacity="0.4" stroke-width="1.4"/>
          <path d="M135 78c18-26 45-49 77-65-14 29-35 56-61 78z" fill="var(--accent)" fill-opacity="0.28" stroke="var(--accent)" stroke-opacity="0.65" stroke-width="1.6"/>
          <path d="M146 82c18-22 37-42 57-60" stroke="var(--fg)" stroke-opacity="0.22" stroke-width="1.4" stroke-linecap="round"/>
          <path d="M96 108c-7 8-2 20 10 17 11-3 28-18 47-38-5-8-11-14-19-17-16 17-30 29-38 38z" fill="var(--fg)" fill-opacity="0.14" stroke="var(--fg)" stroke-opacity="0.42" stroke-width="1.5"/>
          <path d="M107 114c12-11 23-22 35-34" stroke="var(--fg)" stroke-opacity="0.32" stroke-width="1.5" stroke-linecap="round"/>
          <circle cx="206" cy="112" r="24" stroke="var(--fg)" stroke-opacity="0.06" stroke-width="1.2"/>
          <circle cx="206" cy="112" r="42" stroke="var(--accent)" stroke-opacity="0.08" stroke-width="1" stroke-dasharray="3 5"/>
        </g>
      </svg>
      <div class="lb-hero-inner">
        <div class="lb-hero-meta">
          <span class="lb-hero-chip"><svg class="lb-chip-leek" viewBox="0 0 24 24" width="13" height="13" fill="none" aria-hidden="true"><path d="M10.5 13c0-3.6.9-6.8 2.8-9.3.7 2.5.9 5.3.3 8.1z" fill="currentColor" opacity="0.72"/><path d="M11.8 14c3-.2 6.1-1.2 8.7-3.4-2.5-.6-5.2-.4-7.7 1z" fill="currentColor" opacity="0.72"/><path d="M10.2 12.8c2.2-3.4 5.5-6.3 9.4-8.4-1.8 3.7-4.3 7.2-7.4 9.9z" fill="currentColor"/><path d="M5.6 17c-.8 1-.2 2.6 1.2 2.2 1.4-.4 3.5-2.3 5.8-4.8-.6-1-1.4-1.8-2.4-2.2-1.9 2.1-3.6 3.7-4.6 4.8z" fill="var(--fg, #f3f4f0)"/></svg>LEEK BUILD v${esc(appVer)}</span>
          ${hwSpec ? `<span class="lb-hero-hw">${esc(hwSpec)}</span>` : ''}
        </div>
        <h1>${esc(verdict(fit, current && t(current.label)))}</h1>
        ${hint}
      </div>
    </div>
    <div class="looks" role="radiogroup" aria-label="${tx('Quality preset')}">
      ${presets.map(item => `<button type="button" class="look${item.id === 'low-vram' && lowVramCard && item !== current ? ' is-recommended' : ''}" role="radio" id="graphics-${item.id}"
        data-action="graphics-preset" data-profile="${item.id}" aria-checked="${item === current}"
        tabindex="${item === entry ? 0 : -1}"${pending ? ' disabled' : ''}>${art(item.id)}<span>${tx(item.label)}</span></button>`).join('')}
      <span class="look custom" role="radio" data-profile="custom" aria-disabled="true"
        aria-checked="${!current && !pending}"><span>${tx('Custom')}</span></span>
    </div>`
}

/** Describe a preset, or the player's own mix, in the side panel. */
export function showPreset(id?: string): void {
  const info = el('row-info')
  if (!info) return
  const presets = graphicsPresets()
  const preset = id === 'custom' ? undefined : presets.find(item => item.id === id) ?? presets.find(matchesPreset)
  document.querySelector('.setting-row.focused')?.classList.remove('focused')
  const value = (key: string) => preset?.settings[key] ?? settingValue(key)
  const textures = value('texture_detail')
  const facts: [string, string][] = [
    ['upscaler_mode', formatChoiceLabel(preset ? value('upscaler_mode') : displayChoice('upscaler_mode'))],
    ['texture_detail', formatChoiceLabel(textures === 'default' ? 'full' : textures)],
    ...['draw_scale', 'crowd_density', 'traffic_density'].map(key => [key, formatSliderReadout(key, value(key)).text] as [string, string]),
  ]
  info.dataset.preset = preset?.id ?? 'custom'
  info.innerHTML = `<h2>${tx(preset?.label ?? 'Custom')}</h2><p>${tx(preset?.hint ?? customHint)}</p>
    <dl class="costs">${facts.map(([key, text]) => `<div><dt>${tx(settingCopy[key].label)}</dt><dd>${esc(text)}</dd></div>`).join('')}</dl>`
}

// Leek Build emblem (stylized leek silhouette), rendered coarser or finer to reflect each preset.
const letter = 'M60 176c-8 10-2 26 12 22 14-4 36-24 60-50l-4-6c26-24 52-58 74-94-40 22-74 52-96 86l-4-4c-18 20-34 36-42 46zm48-40c0-36 8-68 27-93 7 25 9 53 3 81l-30 12zm14 10c30-2 62-12 89-34-25-6-53-4-79 10l-10 24z'

function drawArt(): void {
  const path = new Path2D(letter)
  for (const canvas of document.querySelectorAll<HTMLCanvasElement>('.look canvas')) {
    const context = canvas.getContext('2d')
    const id = canvas.dataset.art!
    const size = canvas.width
    const grid = id === 'low-vram' ? 8 : id === 'max-fps' ? 11 : id === 'performance' ? 20 : size
    const source = document.createElement('canvas')
    source.width = source.height = grid
    const draw = source.getContext('2d', { willReadFrequently: grid < size })
    if (!context || !draw) continue
    const look = canvas.closest<HTMLElement>('.look')!
    const color = getComputedStyle(look).color
    const alpha = look.getAttribute('aria-checked') === 'true' ? 0.24 : 0.15
    draw.scale(grid / 256, grid / 256)
    draw.fillStyle = draw.strokeStyle = color
    draw.fill(path)
    if (id === 'quality') {
      draw.save()
      draw.clip(path)
      draw.globalCompositeOperation = 'destination-out'
      draw.lineWidth = 4
      draw.beginPath()
      for (let x = -20; x < 40; x++) {
        draw.moveTo(x * 14, 260)
        draw.lineTo(x * 14 + 60, 0)
      }
      draw.stroke()
      draw.restore()
      draw.lineWidth = 6
      draw.stroke(path)
    }
    context.clearRect(0, 0, size, size)
    context.globalAlpha = alpha
    if (grid === size) {
      context.drawImage(source, 0, 0)
      continue
    }
    const pixels = draw.getImageData(0, 0, grid, grid).data
    const step = size / grid
    context.fillStyle = color
    for (let x = 0; x < grid; x++) {
      for (let y = 0; y < grid; y++) {
        const cover = pixels[(y * grid + x) * 4 + 3] / 255
        if (cover <= 0.12) continue
        context.globalAlpha = alpha * cover
        context.fillRect(x * step + 0.5, y * step + 0.5, step - 1.5, step - 1.5)
      }
    }
  }
}

export function drawGraphicsTop(fit: ConfigFit, show: boolean): void {
  const host = el('graphics-top')
  if (!host) return
  host.hidden = !show
  replaceContent(host, show ? renderGraphicsTop(fit) : '')
  if (show) drawArt()
}
