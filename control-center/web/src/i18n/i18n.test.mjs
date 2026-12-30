import assert from 'node:assert/strict'
import test from 'node:test'
import { languages, preferredLanguage, translator } from './index.mjs'

test('language resources preserve keys and named parameters', () => {
  const en = languages.en.messages
  const parameters = value => [...value.matchAll(/\{(\w+)\}/g)].map(match => match[1]).sort()
  for (const { messages } of Object.values(languages)) {
    assert.deepEqual(Object.keys(messages).sort(), Object.keys(en).sort())
    for (const key of Object.keys(en)) {
      assert.deepEqual(parameters(messages[key]), parameters(en[key]), key)
    }
  }
})

test('matches browser preferences by script and respects stored language', () => {
  assert.equal(preferredLanguage('en', ['zh-CN']), 'en')
  assert.equal(preferredLanguage(null, ['zh-Hans-SG']), 'zh-CN')
  assert.equal(preferredLanguage(null, ['zh-Hant-TW', 'en-GB']), 'en')
  assert.equal(preferredLanguage(null, ['fr']), 'en')
})

test('missing translations fall back one key at a time', () => {
  const messages = languages['zh-CN'].messages
  const saved = messages.window
  try {
    delete messages.window
    assert.equal(translator('zh-CN')('window', { id: '42' }), 'Window #42')
    assert.equal(translator('zh-CN')('traffic'), '流量')
  } finally {
    messages.window = saved
  }
})
