export function QueryStatus({ read, t }) {
  if (read.loading) return <p role="status" className="muted">{t('loading')}</p>
  if (!read.error) return null
  const { code, status, requestId } = read.error
  const message = {
    traffic_access_restricted: 'restricted', invalid_range: 'invalidRange', too_many_agents: 'tooManyAgents',
    agent_not_found: 'agentNotFound', report_unavailable: 'unavailable',
  }[code] ?? (status >= 500 ? 'unavailable' : 'error')
  return (
    <div className="error query-error">
      <div role="alert">
        <strong>{t(message)}</strong>
        {requestId && <code>{t('requestId', { id: requestId })}</code>}
      </div>
      {code !== 'traffic_access_restricted' && <button type="button" onClick={read.refresh}>{t('retry')}</button>}
    </div>
  )
}

export function DataTable({ columns, children }) {
  return (
    <div className="table-scroll">
      <table>
        <thead><tr>{columns.map(column => <th key={column} scope="col">{column}</th>)}</tr></thead>
        <tbody>{children}</tbody>
      </table>
    </div>
  )
}

export function Facts({ entries }) {
  return <dl>{entries.map(([label, value]) => (
    <div className="fact" key={label}><dt>{label}</dt><dd>{value}</dd></div>
  ))}</dl>
}

export function Pagination({ index, next, onChange, t, number }) {
  if (!index && !next) return null
  return (
    <div className="pagination">
      <span className="muted">{t('page', { number: number(index + 1) })}</span>
      <button type="button" className="secondary" disabled={!index} onClick={() => onChange(-1)}>{t('previous')}</button>
      <button type="button" className="secondary" disabled={!next} onClick={() => onChange(1, next)}>{t('next')}</button>
    </div>
  )
}

export function WindowState({ window, t }) {
  return (
    <span className="badges">
      <span className={`badge ${window.complete ? 'active' : 'pending'}`}>{t(window.complete ? 'complete' : 'incomplete')}</span>
      {window.truncated && <span className="badge pending">{t('truncated')}</span>}
    </span>
  )
}
