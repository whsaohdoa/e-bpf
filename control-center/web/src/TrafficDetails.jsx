import { useCallback, useState } from 'react'
import { getJson, trafficUrl, useRead } from './api.js'
import { DataTable, Facts, Pagination, QueryStatus, WindowState } from './ReadViews.jsx'
import { ruleKey, RuleIdentity, Verdict } from './TrafficOverview.jsx'

const agentTones = { applied: 'active', awaiting_ack: 'pending', ahead: 'pending', rejected: 'blocked', failed: 'blocked' }

export function AgentDetail({ agent, t, fmt }) {
  const load = useCallback(signal => getJson(trafficUrl('config-status', { agent_id: agent }), signal), [agent])
  const read = useRead(load)
  const status = read.data
  const ack = status?.ack
  return (
    <section className="card detail">
      <div className="section-heading">
        <h2>{t('agentDetails')} · <code>{agent}</code></h2>
        <button type="button" className="secondary" onClick={read.refresh}>{t('refresh')}</button>
      </div>
      <QueryStatus read={read} t={t} />
      {status && <>
        <h3>{t('configuration')}</h3>
        <Facts entries={[
          [t('machine'), status.machine_id ?? t('missing')], [t('group'), status.group_id ?? t('missing')],
          [t('status'), <span className={`badge ${agentTones[status.state] ?? ''}`}>{t(status.state)}</span>],
          [t('desiredVersion'), fmt.number(status.desired_version)], [t('appliedVersion'), fmt.number(status.applied_version)],
        ]} />
        <h3>{t('targetAck')}</h3>
        {ack ? <Facts entries={[
          [t('status'), <span className={`badge ${agentTones[ack.result] ?? ''}`}>{t(ack.result)}</span>],
          [t('receivedAt'), fmt.date(ack.received_at)], [t('appliedAt'), fmt.date(ack.applied_at)],
          [t('applyTime'), ack.apply_ms == null ? t('missing') : t('durationMs', { value: fmt.number(ack.apply_ms) })],
          [t('degradedFeatures'), ack.degraded_features.join(', ') || t('missing')],
          ...(ack.error_code ? [[t('errorCode'), <code>{ack.error_code}</code>]] : []),
          ...(ack.error_detail ? [[t('errorDetail'), ack.error_detail]] : []),
        ]} /> : <p className="muted">{t('noAck')}</p>}
      </>}
    </section>
  )
}

function SampleFacts({ row, t, fmt }) {
  return (
    <section className="sample-detail" aria-label={t('sampleDetails')}>
      <h3>{t('sampleDetails')}</h3>
      <Facts entries={[
        [t('rawTuple'), <code>{row.five_tuple}</code>], [t('hash'), <code>{row.key_hash}</code>],
        [t('sourcePrefix'), <code>{row.src_prefix}</code>], [t('destination'), <code>{destination(row)}</code>],
        [t('offset'), t('offsetNs', { value: fmt.number(row.ts_offset_ns) })],
        [t('direction'), fmt.number(row.direction)], [t('family'), fmt.number(row.family)],
        [t('protocol'), fmt.number(row.protocol)], [t('verdict'), <Verdict action={row.action} t={t} fmt={fmt} />],
        [t('reason'), fmt.number(row.reason)], [t('ruleIndex'), fmt.number(row.rule_index)],
      ]} />
    </section>
  )
}

const sampleKey = row => row.key_hash + '/' + row.ts_offset_ns
const destination = row => row.family === 6 ? `[${row.dst_addr}]:${row.dst_port}` : `${row.dst_addr}:${row.dst_port}`

function Samples({ window, t, fmt }) {
  const [cursors, setCursors] = useState([''])
  const [selected, setSelected] = useState(null)
  const cursor = cursors.at(-1)
  const load = useCallback(signal => getJson(trafficUrl('samples', {
    agent_ids: window.agent_id, window_start: window.window_start, window_id: window.window_id,
    limit: 20, ...(cursor ? { cursor } : {}),
  }), signal), [window.agent_id, window.window_start, window.window_id, cursor])
  const read = useRead(load)
  const samples = read.data
  return (
    <section className="card">
      <h2>{t('samples')}</h2>
      <QueryStatus read={read} t={t} />
      {samples?.items.length ? (
        <DataTable columns={['sourcePrefix', 'destination', 'protocol', 'verdict', 'ruleIndex', ''].map(key => key ? t(key) : '')}>
          {samples.items.map(row => (
            <tr key={sampleKey(row)}>
              <td><code>{row.src_prefix}</code></td><td><code>{destination(row)}</code></td>
              <td>{fmt.number(row.protocol)}</td><td><Verdict action={row.action} t={t} fmt={fmt} /></td><td>{fmt.number(row.rule_index)}</td>
              <td><button type="button" className="link" aria-expanded={selected === row}
                onClick={() => setSelected(selected === row ? null : row)}>{t('viewSample')}</button></td>
            </tr>
          ))}
        </DataTable>
      ) : samples && <p className="muted">{t(cursors.length > 1 || samples.next_cursor ? 'pageEmpty' : 'noSamples')}</p>}
      {selected && <SampleFacts row={selected} t={t} fmt={fmt} />}
      {samples && <Pagination index={cursors.length - 1} next={samples.next_cursor} onChange={(direction, next) => {
        setSelected(null)
        setCursors(direction < 0 ? cursors.slice(0, -1) : [...cursors, next])
      }} t={t} number={fmt.number} />}
    </section>
  )
}

export function WindowDetail({ item, onAgent, t, fmt }) {
  const { window, rule_hits: hits } = item
  return (
    <>
      <section className="detail-heading">
        <div className="section-heading">
          <h2>{t('window', { id: fmt.number(window.window_id) })}</h2>
          <button type="button" className="secondary" onClick={onAgent}>{t('agentDetails')}</button>
        </div>
        <Facts entries={[
          [t('windowStart'), fmt.date(window.window_start)], [t('agent'), <code>{window.agent_id}</code>],
          [t('configVersion'), fmt.number(window.config_version)], [t('duration'), t('durationMs', { value: fmt.number(window.window_ms) })],
          [t('addressPrefixes'), t('prefixLengths', { v4: fmt.number(window.src_prefix_v4_bits), v6: fmt.number(window.src_prefix_v6_bits) })],
          [t('reportState'), <WindowState window={window} t={t} />],
        ]} />
      </section>
      {window.truncated && <p className="card warning">{t('truncatedDetail')}</p>}
      <section className="card">
        <h2>{t('ruleHits')}</h2>
        {hits.length ? (
          <DataTable columns={['historicalRule', 'configVersion', 'ruleIndex', 'verdict', 'reason', 'packets'].map(t)}>
            {hits.map(hit => (
              <tr key={ruleKey(hit)}>
                <td><RuleIdentity hit={hit} t={t} /></td>
                <td>{fmt.number(hit.config_version)}</td><td>{fmt.number(hit.rule_index)}</td>
                <td><Verdict action={hit.action} t={t} fmt={fmt} /></td>
                <td>{fmt.number(hit.reason)}</td><td>{fmt.number(hit.packets)}</td>
              </tr>
            ))}
          </DataTable>
        ) : <p className="muted">{t('noHits')}</p>}
      </section>
      <Samples window={window} t={t} fmt={fmt} />
    </>
  )
}
