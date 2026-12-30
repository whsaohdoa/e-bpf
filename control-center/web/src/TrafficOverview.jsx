import { DataTable } from './ReadViews.jsx'

export function Verdict({ action, t, fmt }) {
  if (action === 0) return <span className="badge active">{t('verdictPass')}</span>
  if (action === 1) return <span className="badge blocked">{t('verdictBlock')}</span>
  return <span className="badge">{t('unknownVerdict', { value: fmt.number(action) })}</span>
}

export function RuleIdentity({ hit, t }) {
  if (hit.attribution === 'matched') return <code>{hit.group_id} / {hit.rule_id}</code>
  return <span className={hit.attribution === 'unresolved' ? 'warning' : 'muted'}>{t(hit.attribution)}</span>
}

export function ruleKey(hit) {
  return JSON.stringify([hit.group_id, hit.rule_id, hit.attribution, hit.action,
    String(hit.reason), String(hit.config_version ?? hit.versions?.[0]?.config_version),
    String(hit.rule_index ?? hit.versions?.[0]?.rule_index)])
}

function Trend({ data, t, fmt }) {
  const { points, interval, range } = data
  const step = { '1m': 60_000, '5m': 300_000, '1h': 3_600_000 }[interval]
  const first = Math.floor(Date.parse(range.from) / step) * step
  const bucketCount = Math.ceil((Date.parse(range.to) - first) / step)
  const buckets = Array.from({ length: bucketCount }, () => [0, 0])
  for (const point of points) {
    const index = (Date.parse(point.bucket_start) - first) / step
    if (point.action === 0 || point.action === 1) buckets[index][point.action] = point.packets
  }
  const max = Math.max(1, ...buckets.map(bucket => Math.max(...bucket.map(Number))))
  const x = index => 66 + index * 650 / Math.max(bucketCount - 1, 1)
  const y = packets => 140 - 124 * Number(packets) / max
  const tickIndices = [...new Set([0, Math.floor(bucketCount / 2), bucketCount - 1])]
  return (
    <section className="card trend">
      <div className="section-heading">
        <div><h2>{t('trend')}</h2><p className="muted">{t('trend' + interval)}</p></div>
        <div className="badges">
          <Verdict action={0} t={t} fmt={fmt} /><Verdict action={1} t={t} fmt={fmt} />
        </div>
      </div>
      {points.length ? (
        <svg viewBox="0 0 752 170" role="img" aria-label={t('trend') + ' · ' + t('trend' + interval)}>
          {[0, max / 2, max].map(value => (
            <g key={value}>
              <line x1="64" x2="724" y1={y(value)} y2={y(value)} className="chart-grid" />
              <text x="57" y={y(value) + 4} textAnchor="end">{fmt.number(Math.round(value))}</text>
            </g>
          ))}
          {tickIndices.map(index => (
            <text key={index} x={x(index)} y="161" textAnchor="middle">{fmt.clock(first + index * step)}</text>
          ))}
          {[0, 1].map(action => (
            <polyline key={action} className={action === 0 ? 'chart-pass' : 'chart-block'}
              points={buckets.map((bucket, index) => `${x(index)},${y(bucket[action])}`).join(' ')} />
          ))}
          {buckets.map(([pass, block], index) => (
            <rect key={index} x={x(index) - 4} y="12" width={Math.max(8, 650 / bucketCount)} height="132" fill="transparent">
              <title>{t('trendPoint', { time: fmt.date(first + index * step), pass: fmt.number(pass), block: fmt.number(block) })}</title>
            </rect>
          ))}
        </svg>
      ) : <p className="muted">{t('noTraffic')}</p>}
    </section>
  )
}

export function TrafficOverview({ data, t, fmt }) {
  return (
    <>
      <p className="muted traffic-range">{t('rangeLabel')} · {fmt.date(data.range.from)} – {fmt.date(data.range.to)}</p>
      <div className="traffic-metrics">
        {[['passPackets', 0, 'pass'], ['blockPackets', 1, 'block']].map(([label, action, tone]) => (
          <section className={`card metric metric-${tone}`} key={label}>
            <h2>{t(label)}</h2>
            <strong>{fmt.number(data.summary.find(row => row.action === action)?.packets ?? 0)}</strong>
          </section>
        ))}
      </div>
      <div className="traffic-overview">
        <Trend data={data} t={t} fmt={fmt} />
        <section className="card">
          <h2>{t('topRules', { count: fmt.number(10) })}</h2>
          {data.rules.length ? (
            <DataTable columns={['historicalRule', 'verdict', 'reason', 'packets'].map(t)}>
              {data.rules.map(hit => (
                <tr key={ruleKey(hit)}>
                  <td><RuleIdentity hit={hit} t={t} />
                    {hit.attribution === 'unresolved' && hit.versions.map(version => (
                      <span className="raw-rule muted" key={ruleKey(version)}>
                        {t('configVersion')} {fmt.number(version.config_version)} · {t('ruleIndex')} {fmt.number(version.rule_index)}
                      </span>
                    ))}
                  </td>
                  <td><Verdict action={hit.action} t={t} fmt={fmt} /></td>
                  <td>{fmt.number(hit.reason)}</td>
                  <td>{fmt.number(hit.packets)}</td>
                </tr>
              ))}
            </DataTable>
          ) : <p className="muted">{t('noRules')}</p>}
        </section>
      </div>
      <details className="card prefixes">
        <summary>{t('sourcePrefixes', { count: fmt.number(10) })}</summary>
        {data.prefixes.length ? (
          <DataTable columns={['sourcePrefix', 'packets', 'samples'].map(t)}>
            {data.prefixes.map(row => (
              <tr key={row.src_prefix}>
                <td><code>{row.src_prefix}</code></td><td>{fmt.number(row.packets)}</td><td>{fmt.number(row.samples)}</td>
              </tr>
            ))}
          </DataTable>
        ) : <p className="muted">{t('noTraffic')}</p>}
      </details>
    </>
  )
}
