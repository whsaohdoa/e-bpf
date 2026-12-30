import en from './en.mjs'
import zh from './zh-CN.mjs'

export const languages = {
  en: { label: 'English', messages: en },
  'zh-CN': { label: '简体中文', messages: zh },
}
export const languageKey = 'cc.language'

export function preferredLanguage(stored, preferences) {
  if (Object.hasOwn(languages, stored)) return stored
  for (const value of preferences) {
    try {
      const locale = new Intl.Locale(value).maximize()
      if (locale.language === 'zh' && locale.script === 'Hans') return 'zh-CN'
      if (locale.language === 'en') return 'en'
    } catch {
      // Ignore malformed locale tags.
    }
  }
  return 'en'
}

export function translator(language) {
  return (key, params = {}) => (languages[language]?.messages[key] ?? en[key] ?? key)
    .replace(/\{(\w+)\}/g, (_, name) => String(params[name] ?? ''))
}

export function formatters(language, t) {
  const numbers = new Intl.NumberFormat(language)
  const times = new Intl.DateTimeFormat(language, {
    dateStyle: 'medium', timeStyle: 'medium', timeZone: 'UTC',
  })
  const shortTimes = new Intl.DateTimeFormat(language, {
    hour: '2-digit', minute: '2-digit', timeZone: 'UTC',
  })
  return {
    number: value => value == null ? t('missing') : numbers.format(value),
    date: value => value ? times.format(new Date(value)) : t('missing'),
    clock: value => shortTimes.format(new Date(value)),
  }
}
