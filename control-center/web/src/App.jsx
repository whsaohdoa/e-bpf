import { useEffect, useState } from 'react'
import { getJson, useRead } from './api.js'
import { DataTable, Facts, QueryStatus } from './ReadViews.jsx'
import Traffic from './Traffic.jsx'
import { formatters, languageKey, languages, preferredLanguage, translator } from './i18n/index.mjs'

const loadMachines = signal => Promise.all([
  getJson('/api/health', signal), getJson('/api/machines', signal),
])

function Machines({ t, fmt }) {
  const read = useRead(loadMachines)
  const [health, machines] = read.data ?? []
  return (
    <main>
      <header className="section-heading">
        <h1>{t('machines')}</h1>
        <button type="button" onClick={read.refresh}>{t('refresh')}</button>
      </header>
      <QueryStatus read={read} t={t} />
      {health && (
        <section className="card">
          <h2>{t('service')}</h2>
          <Facts entries={[
            [t('service'), health.service], [t('role'), health.role], [t('version'), health.version], [t('utc'), fmt.date(health.utc)],
          ]} />
        </section>
      )}
      {machines && (
        <section className="card">
          <h2>{t('machines')} ({fmt.number(machines.length)})</h2>
          {machines.length ? (
            <DataTable columns={['machine', 'name', 'group', 'status', 'lastSeen'].map(t)}>
              {machines.map(machine => (
                <tr key={machine.id}>
                  <td><code>{machine.id}</code></td><td>{machine.name}</td>
                  <td>{machine.group_name} <span className="muted">({machine.group_id})</span></td>
                  <td><span className={`badge ${machine.status}`}>{t(machine.status)}</span></td>
                  <td className="muted">{fmt.date(machine.last_seen)}</td>
                </tr>
              ))}
            </DataTable>
          ) : <p className="muted">{t('noMachines')}</p>}
        </section>
      )}
    </main>
  )
}

const currentPage = () => window.location.hash === '#traffic' ? 'traffic' : 'machines'

export default function App() {
  const [page, setPage] = useState(currentPage)
  const [visitedTraffic, setVisitedTraffic] = useState(() => currentPage() === 'traffic')
  const [language, setLanguage] = useState(() => preferredLanguage(localStorage.getItem(languageKey), navigator.languages))
  const t = translator(language)
  const fmt = formatters(language, t)

  useEffect(() => {
    document.documentElement.lang = language
    document.title = t('controlCenter')
    localStorage.setItem(languageKey, language)
  }, [language])

  useEffect(() => {
    const navigate = () => {
      const next = currentPage()
      setPage(next)
      if (next === 'traffic') setVisitedTraffic(true)
    }
    window.addEventListener('hashchange', navigate)
    return () => window.removeEventListener('hashchange', navigate)
  }, [])

  return (
    <>
      <nav className="app-nav" aria-label={t('navigation')}>
        <strong>{t('controlCenter')}</strong>
        {['machines', 'traffic'].map(item => (
          <a key={item} href={`#${item}`} aria-current={item === page ? 'page' : undefined}>{t(item)}</a>
        ))}
        <select aria-label={t('language')} value={language} onChange={event => setLanguage(event.target.value)}>
          {Object.entries(languages).map(([tag, entry]) => <option key={tag} value={tag} lang={tag}>{entry.label}</option>)}
        </select>
      </nav>
      {page === 'machines' && <Machines t={t} fmt={fmt} />}
      {visitedTraffic && <div hidden={page !== 'traffic'}><Traffic active={page === 'traffic'} t={t} fmt={fmt} /></div>}
    </>
  )
}
