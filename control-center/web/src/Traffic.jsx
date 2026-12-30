import { useCallback, useState } from 'react'
import { getJson, trafficUrl, useRead } from './api.js'
import { Pagination, QueryStatus, DataTable, WindowState } from './ReadViews.jsx'
import { TrafficOverview } from './TrafficOverview.jsx'
import { AgentDetail, WindowDetail } from './TrafficDetails.jsx'

const spans = { last15m: 15, lastHour: 60, last24h: 1440, last7d: 10080 }
const pageSize = 20
const livePollMs = 2000
const blankPage = { cursors: [''], frozen: null }
const blankFilters = { machine: '', agent: '', period: 'last15m', from: '', to: '' }

const readDirectory = signal => Promise.all([
  getJson(trafficUrl('agents'), signal), getJson('/api/machines', signal),
])

function activeRange(filters) {
  const end = Date.now()
  return filters.range ?? {
    from: new Date(end - spans[filters.period] * 60_000).toISOString(),
    to: new Date(end).toISOString(),
  }
}

function parseRange(filters) {
  const from = Date.parse(filters.from + 'Z')
  const to = Date.parse(filters.to + 'Z')
  if (!Number.isFinite(from) || !Number.isFinite(to) || from >= to || to - from > 30 * 86_400_000) return null
  return { from: new Date(from).toISOString(), to: new Date(to).toISOString() }
}

function getInterval({ from, to }) {
  const minutes = (Date.parse(to) - Date.parse(from)) / 60_000
  return minutes <= 900 ? '1m' : minutes <= 4500 ? '5m' : '1h'
}

function windowKey(window) {
  return window.agent_id + '/' + window.window_id
}

async function loadOverview(scope, page, signal) {
  const range = page.frozen ?? activeRange(scope)
  const interval = getInterval(range)
  const params = { agent_ids: scope.ids, ...range }
  const cursor = page.cursors.at(-1)
  const query = (endpoint, filters) => getJson(trafficUrl(endpoint, { ...params, ...filters }), signal)
  const [summary, timeseries, rules, windows, prefixes] = await Promise.all([
    query('summary', { group_by: 'action' }),
    query('timeseries', { group_by: 'action', interval }),
    query('rule-summary', { limit: 10 }),
    query('window-rules', { limit: pageSize, ...(cursor ? { cursor } : {}) }),
    query('summary', { group_by: 'src_prefix', limit: 10 }),
  ])
  return { range, interval, summary: summary.items, points: timeseries.points,
    rules: rules.items, prefixes: prefixes.items, windows: windows.items, next: windows.next_cursor }
}

export default function Traffic({ active, t, fmt }) {
  const directory = useRead(readDirectory)
  const [draft, setDraft] = useState(null)
  const [selection, setSelection] = useState(null)
  const [validation, setValidation] = useState(null)
  const [page, setPage] = useState(blankPage)
  const [detail, setDetail] = useState(null)
  const [agents, machines] = directory.data ?? [[], []]
  const machineNames = new Map(machines.map(machine => [machine.id, machine.name]))
  const machineIds = [...new Set([...machineNames.keys(), ...agents.map(agent => agent.machine_id).filter(Boolean)])].sort()
  const firstAgent = agents[0]?.agent_id ?? ''
  const initial = { ...blankFilters, agent: firstAgent }
  const filters = draft ?? initial
  const initialScope = useCallback(signal => loadOverview({ ...initial, ids: firstAgent }, page, signal),
    [firstAgent, page])
  const selectedScope = useCallback(signal => loadOverview(selection, page, signal), [selection, page])
  const load = selection ? selectedScope : firstAgent ? initialScope : null
  const live = !page.frozen && (selection?.period ?? initial.period) !== 'custom'
  const poll = live && active && !detail
  const overview = useRead(active && !detail ? load : null, poll ? livePollMs : 0)
  const currentAgent = selection ? selection.agent : firstAgent

  const filteredAgents = agents.filter(agent => !filters.machine || agent.machine_id === filters.machine)
  const change = (name, value) => setDraft(previous => ({
    ...(previous ?? initial), [name]: value, ...(name === 'machine' ? { agent: '' } : {}),
  }))

  function apply(event) {
    event.preventDefault()
    const range = filters.period === 'custom' ? parseRange(filters) : null
    const ids = filters.agent ? [filters.agent] : filters.machine ? filteredAgents.map(agent => agent.agent_id) : []
    const issue = ids.length > 50 ? 'tooManyAgents' : !ids.length
      ? (filters.machine ? 'machineEmpty' : 'selectAgent')
      : filters.period === 'custom' && !range ? 'invalidRange' : null
    setValidation(issue)
    if (issue) return
    setSelection({ ...filters, range, ids: ids.join(',') })
    setPage(blankPage)
    setDetail(null)
  }

  function changePage(direction, next) {
    setPage({
      frozen: page.frozen ?? overview.data.range,
      cursors: direction < 0 ? page.cursors.slice(0, -1) : [...page.cursors, next],
    })
  }

  function refresh() {
    if (page.frozen && page.cursors.length === 1) setPage(blankPage)
    else overview.refresh()
  }

  return (
    <main className="traffic-main">
      <header><h1>{t('traffic')}</h1></header>
      <QueryStatus read={directory} t={t} />
      {directory.data && !agents.length && <p className="card muted">{t('catalogEmpty')}</p>}
      {!!agents.length && (
        <form className="card filters" onSubmit={apply}>
          <label>{t('machine')}
            <select value={filters.machine} onChange={event => change('machine', event.target.value)}>
              <option value="">{t('allMachines')}</option>
              {machineIds.map(id => <option key={id} value={id}>{machineNames.get(id) ?? id}</option>)}
            </select>
          </label>
          <label>{t('agent')}
            <select value={filters.agent} onChange={event => change('agent', event.target.value)}>
              <option value="">{t(filters.machine ? 'machineAgents' : 'selectAgent')}</option>
              {filteredAgents.map(agent => <option key={agent.agent_id}>{agent.agent_id}</option>)}
            </select>
          </label>
          <label>{t('timeRange')}
            <select value={filters.period} onChange={event => change('period', event.target.value)}>
              {[...Object.keys(spans), 'custom'].map(period => <option key={period} value={period}>{t(period)}</option>)}
            </select>
          </label>
          {filters.period === 'custom' && ['from', 'to'].map(name => (
            <label key={name}>{t(name)}
              <input type="datetime-local" step="1" value={filters[name]} onChange={event => change(name, event.target.value)} required />
            </label>
          ))}
          <button>{t('apply')}</button>
          {!detail && <button type="button" className="secondary" onClick={refresh}>{t('refresh')}</button>}
          {poll && <span className="live-text">{t('live')}</span>}
          {currentAgent && !detail && (
            <button type="button" className="secondary agent-button" onClick={() => setDetail({ agent: currentAgent })}>
              {t('agentDetails')}
            </button>
          )}
          {validation && <span className="filter-error" role="alert">{t(validation)}</span>}
        </form>
      )}
      {detail && (
        <button type="button" className="link back-link" onClick={() => setDetail(detail.back ?? null)}>
          ← {t(detail.item ? 'windowList' : 'back')}
        </button>
      )}
      {detail?.item && <WindowDetail key={windowKey(detail.item.window)} item={detail.item}
        onAgent={() => setDetail({ agent: detail.item.window.agent_id, back: detail })} t={t} fmt={fmt} />}
      {detail?.agent && <AgentDetail key={detail.agent} agent={detail.agent} t={t} fmt={fmt} />}
      {!detail && <QueryStatus read={overview} t={t} />}
      {!detail && overview.data && <>
        <TrafficOverview data={overview.data} t={t} fmt={fmt} />
        <section className="card">
          <h2>{t('interception')}</h2>
          {overview.data.windows.length ? (
            <DataTable columns={['windowStart', 'agent', 'configVersion', 'blockPackets', 'rows', 'reportState', ''].map(key => key ? t(key) : '')}>
              {overview.data.windows.map(item => {
                const { window, rule_hits: hits } = item
                const blocked = hits.filter(hit => hit.action === 1)
                  .reduce((total, hit) => total + BigInt(hit.packets), 0n)
                return (
                  <tr key={windowKey(window)}>
                    <td><time dateTime={window.window_start}>{fmt.date(window.window_start)}</time>
                      <span className="window-id muted">#{fmt.number(window.window_id)}</span></td>
                    <td><button type="button" className="link" onClick={() => setDetail({ agent: window.agent_id })}>{window.agent_id}</button></td>
                    <td>{fmt.number(window.config_version)}</td><td>{fmt.number(blocked)}</td><td>{fmt.number(window.row_count)}</td>
                    <td><WindowState window={window} t={t} /></td>
                    <td><button type="button" className="link" onClick={() => setDetail({ item })}>{t('viewWindow')} →</button></td>
                  </tr>
                )
              })}
            </DataTable>
          ) : <p className="muted">{t('noWindows')}</p>}
          <Pagination index={page.cursors.length - 1} next={overview.data.next}
            onChange={changePage} t={t} number={fmt.number} />
        </section>
      </>}
    </main>
  )
}
