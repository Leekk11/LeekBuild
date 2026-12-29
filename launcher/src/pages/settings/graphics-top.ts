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
  const appVer = state.boot?.appVersion || '1.1.5'
  const lowVramCard = (hw?.vramBytes ?? 0) > 0 && (hw?.vramBytes ?? 0) < 8.5 * 2 ** 30
  return `<div class="verdict lb-hero">
      <div class="lb-hero-grid" aria-hidden="true"></div>
      <svg class="lb-hero-skyline" viewBox="0 0 340 120" fill="none" aria-hidden="true">
        <path d="M12 120V68h20v52M38 120V46h24v74M68 120V28h30v92M104 120V56h22v64M132 120V16h34v104M172 120V40h28v80M206 120V24h36v96M248 120V54h26v66M280 120V36h32v84" fill="var(--accent)" fill-opacity="0.35"/>
        <path d="M0 98 Q100 78 190 92 T340 84" stroke="var(--accent)" stroke-width="2" stroke-opacity="0.7"/>
      </svg>
      <div class="lb-hero-inner">
        <div class="lb-hero-meta">
          <span class="lb-hero-chip">LEEK BUILD v${esc(appVer)}</span>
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

// Leek Build emblem, rendered coarser or finer to reflect each preset.
const letter = 'M68 58h36v106h84v34H68V58zm62 84l58-84h-40l-34 52v32h16z'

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
