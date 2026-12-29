'use strict';
const i18n = (() => {
  const fallback = 'en';
  const storageKey = 'traffic-console.locale';
  const languages = Object.keys(consoleLocales);
  const localeInfo = languages.map(tag => [tag, new Intl.Locale(tag).maximize()]);
  const bindings = new WeakMap();
  let locale, numbers, receivedPercent, percentages, durationPart, dateTime, time, list, plurals;
  const fallbackPlurals = new Intl.PluralRules(fallback);

  function initialLanguage() {
    try {
      const saved = localStorage.getItem(storageKey);
      if (languages.includes(saved)) return saved;
    } catch {
      // Storage can be blocked in some browser contexts.
    }
    for (const tag of navigator.languages?.length ? navigator.languages : [navigator.language]) {
      try {
        const preferred = new Intl.Locale(tag);
        const exact = languages.find(language => language === preferred.baseName);
        if (exact) return exact;
        const {language, script} = preferred.maximize();
        const match = localeInfo.find(([, info]) => info.language === language && info.script === script);
        if (match) return match[0];
      } catch {
        // Skip malformed language tags.
      }
    }
    return fallback;
  }

  function setLanguage(language, persist = false) {
    locale = languages.includes(language) ? language : fallback;
    document.documentElement.lang = locale;
    numbers = new Intl.NumberFormat(locale);
    receivedPercent = new Intl.NumberFormat(locale, {
      style:'percent', minimumFractionDigits:1, maximumFractionDigits:1
    });
    percentages = new Intl.NumberFormat(locale, {style:'percent', maximumFractionDigits:3});
    durationPart = new Intl.NumberFormat(locale, {minimumIntegerDigits:2, useGrouping:false});
    dateTime = new Intl.DateTimeFormat(locale, {dateStyle:'medium', timeStyle:'short'});
    time = new Intl.DateTimeFormat(locale, {timeStyle:'medium'});
    list = new Intl.ListFormat(locale);
    plurals = new Intl.PluralRules(locale);
    if (persist) {
      try { localStorage.setItem(storageKey, locale); } catch {}
    }
  }

  function message(language, key, rules, count) {
    const messages = consoleLocales[language][1];
    if (!Object.hasOwn(messages, key)) return undefined;
    const entry = messages[key];
    return typeof entry === 'string' ? entry : entry[rules.select(count)] ?? entry.other;
  }

  function t(key, params = {}, count) {
    const template = message(locale, key, plurals, count) ?? message(fallback, key, fallbackPlurals, count) ?? key;
    return template.replace(/\{(\w+)\}/g, (placeholder, name) => Object.hasOwn(params, name) ? params[name] : placeholder);
  }

  function apply(element) {
    const {i18n: key, i18nAriaLabel, i18nValue} = element.dataset;
    if (key) element.textContent = t(key, bindings.get(element)?.());
    if (i18nAriaLabel) element.setAttribute('aria-label', t(i18nAriaLabel));
    if (i18nValue) element.value = t(i18nValue);
  }

  function bind(element, key, params) {
    element.dataset.i18n = key;
    if (params) bindings.set(element, params);
    else bindings.delete(element);
    apply(element);
    return element;
  }

  function formatDate(formatter, value) {
    const date = value instanceof Date ? value : new Date(Number(value));
    return value == null || !Number.isFinite(date.getTime()) ? t('common.unavailable') : formatter.format(date);
  }

  setLanguage(initialLanguage());
  return {
    t, bind, setLanguage,
    get locale() { return locale; },
    languageOptions: () => languages.map(tag => {
      const option = new Option(consoleLocales[tag][0], tag);
      option.lang = tag;
      return option;
    }),
    apply: () => document.querySelectorAll('[data-i18n], [data-i18n-aria-label], [data-i18n-value]').forEach(apply),
    number: value => value == null ? t('common.unavailable') : numbers.format(value),
    percent: value => value == null ? t('common.unavailable') : percentages.format(value),
    receivedPercent: value => receivedPercent.format(value),
    durationPart: value => durationPart.format(value),
    dateTime: value => formatDate(dateTime, value),
    time: value => formatDate(time, value),
    list: values => list.format(values)
  };
})();
