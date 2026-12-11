// @ts-check
// Only portable UI preferences belong in a new account template. Never copy
// credentials, browser storage, endpoints, model packages or service ports.
import fs from 'node:fs'
import path from 'node:path'
import { readObsPreference } from './view-preferences.js'

export const DEFAULT_PLATFORMS = /** @type {const} */ (['Majsoul', 'MajsoulJp', 'MajsoulEn', 'Tenhou'])
const SORTED_DEFAULT_PLATFORMS = [...DEFAULT_PLATFORMS].sort().join()

/** @typedef {{ autoplay: 'off' | 'play' | 'continue', quick_confirm: boolean, pointer_lean: boolean, pointer_trail: boolean, auto_win: boolean, obs_output: boolean }} GameDefaults */
/** @typedef {typeof DEFAULT_PLATFORMS[number]} DefaultPlatform */
/** The web clients' templates only: a HoloMahjong account is observed only and
 * has none of these settings, so it has no template (`profiles.js` `mirrorConfig`).
 * @typedef {Record<DefaultPlatform, GameDefaults>} ProfileDefaults */

/** @param {string | null} home @param {DefaultPlatform} platform @returns {GameDefaults} */
export function importDefaults(home, platform) {
  const file = home && path.join(home, 'config.toml')
  const config = file && fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : ''
  /** @param {string} section @param {string} key @param {boolean} fallback */
  const boolean = (section, key, fallback) => {
    const body = config.match(new RegExp(`^\\s*\\[${section}\\][^\\S\\r\\n]*(?:#[^\\r\\n]*)?\\r?\\n([\\s\\S]*?)(?=^\\s*\\[|$(?![\\s\\S]))`, 'm'))?.[1]
    const value = body?.match(new RegExp(`^\\s*${key}\\s*=\\s*(true|false)\\s*(?:#[^\\r\\n]*)?$`, 'm'))?.[1]
    return value === undefined ? fallback : value === 'true'
  }
  return {
    autoplay: !boolean('autoplay', 'enabled', false) ? 'off' : boolean('monitor', 'auto_continue', false) ? 'continue' : 'play',
    quick_confirm: boolean('monitor', 'quick_confirm', true),
    pointer_lean: boolean('monitor', 'pointer_lean', true),
    pointer_trail: boolean('monitor', 'pointer_trail', true),
    auto_win: platform !== 'Tenhou' && boolean('monitor', 'auto_win', true),
    obs_output: readObsPreference(home),
  }
}

/** Read saved defaults, seeding missing regional Majsoul templates from an
 *  existing Majsoul entry written by an older build.
 * @param {unknown} value @returns {ProfileDefaults} */
export function loadDefaults(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('新档案默认设置无法识别。')
  const record = /** @type {Record<string, unknown>} */ (value)
  const keys = Object.keys(record)
  if (keys.every(key => DEFAULT_PLATFORMS.includes(/** @type {DefaultPlatform} */ (key)))
    && record.Majsoul !== undefined && record.Tenhou !== undefined) {
    return validateDefaults({
      Majsoul: record.Majsoul,
      MajsoulJp: record.MajsoulJp ?? record.Majsoul,
      MajsoulEn: record.MajsoulEn ?? record.Majsoul,
      Tenhou: record.Tenhou,
    })
  }
  return validateDefaults(value)
}

/** @param {unknown} value @returns {ProfileDefaults} */
export function validateDefaults(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('新档案默认设置无法识别。')
  const record = /** @type {Record<string, any>} */ (value)
  for (const platform of DEFAULT_PLATFORMS) {
    const settings = record[platform]
    if (!settings || !['off', 'play', 'continue'].includes(settings.autoplay)
      || ['quick_confirm', 'pointer_lean', 'pointer_trail', 'auto_win', 'obs_output'].some(key => typeof settings[key] !== 'boolean')
      || Object.keys(settings).sort().join() !== 'auto_win,autoplay,obs_output,pointer_lean,pointer_trail,quick_confirm'
      || platform === 'Tenhou' && settings.auto_win) throw new Error('新档案默认设置无效。')
  }
  if (Object.keys(record).sort().join() !== SORTED_DEFAULT_PLATFORMS) throw new Error('新档案默认设置无效。')
  return structuredClone(/** @type {ProfileDefaults} */ (value))
}
