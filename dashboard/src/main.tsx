import { useCallback, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import type { FormEvent } from 'react'
import './style.css'

type Job = {
  id: string
  repository: string
  pr: number
  head: string
  intent: string
  state: string
  attempt: number
  updated_at: number
  outcome: string | null
}

type Finding = { path: string; line: number; severity: string; message: string }
type Audit = {
  spec: { actor: string | null; failed_check: string | null }
  mutations: { operation: string; state: string; result_head: string | null; created_at: number }[]
  report: {
    review?: { summary: string; findings: Finding[] }
    verification?: { risk: string; rationale: string }
    repair_explanation?: string
    path?: string
    commit?: string
  } | null
}

const label = (state: string) => state.replaceAll('_', ' ')
const time = (seconds: number) => new Date(seconds * 1000).toLocaleString()
const active = new Set(['queued', 'running'])
const attention = new Set(['failed', 'needs_attention'])

async function get<T>(path: string, token: string, signal: AbortSignal): Promise<T> {
  const response = await fetch(path, { signal, headers: { Authorization: 'Bearer ' + token } })
  if (response.status === 401) throw new Error('The dashboard token was rejected.')
  if (!response.ok) throw new Error('Could not load operations data. Try refreshing.')
  return response.json() as Promise<T>
}

function App() {
  const [token, setToken] = useState('')
  const [draft, setDraft] = useState('')
  const [activity, setActivity] = useState<{ jobs: Job[]; alerts: Job[] } | null>(null)
  const jobs = activity?.jobs
  const [selected, setSelected] = useState<string | null>(null)
  const [filter, setFilter] = useState('all')
  const [query, setQuery] = useState('')
  const [failure, setFailure] = useState('')
  const [refresh, setRefresh] = useState(0)
  const reload = useCallback(() => setRefresh(value => value + 1), [])

  useEffect(() => {
    if (!token) return
    const controller = new AbortController()
    let timer: number | undefined
    async function update() {
      try {
        const result = await get<Job[]>('/api/jobs', token, controller.signal)
        if (controller.signal.aborted) return
        setActivity(previous => {
          if (!previous) return { jobs: result, alerts: [] }
          const known = new Set(previous.jobs.filter(job => attention.has(job.state)).map(job => job.id))
          const unread = new Set(previous.alerts.map(job => job.id))
          const alerts = result.filter(job => attention.has(job.state) && (!known.has(job.id) || unread.has(job.id)))
          return { jobs: result, alerts }
        })
        setFailure('')
      } catch (error) {
        if (!controller.signal.aborted) setFailure((error as Error).message)
      } finally {
        if (!controller.signal.aborted) timer = window.setTimeout(update, 8_000)
      }
    }
    void update()
    return () => { controller.abort(); window.clearTimeout(timer) }
  }, [token, refresh])

  useEffect(() => {
    if (!selected) return
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setSelected(null)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [selected])

  function connect(event: FormEvent) {
    event.preventDefault()
    setFailure('')
    setToken(draft.trim())
    setDraft('')
  }

  function disconnect() {
    setToken('')
    setActivity(null)
    setSelected(null)
    setFailure('')
  }

  const normalized = query.trim().toLowerCase()
  const visible = jobs?.filter(job => {
    const match = filter === 'all' || filter === 'active' && active.has(job.state)
      || filter === 'attention' && attention.has(job.state) || filter === job.state
    return match && [job.repository, '#' + job.pr, job.head, job.intent].some(value => value.includes(normalized))
  })
  const current = jobs?.find(job => job.id === selected)
  return (
    <>
      <header className="mast">
        <div className="mast-inner">
          <a className="brand" href="/" aria-label="Open Ship AI home"><span className="mark" aria-hidden="true">↗</span> Open Ship AI</a>
          {token && <button className="plain" onClick={disconnect}>Disconnect</button>}
        </div>
      </header>
      <main>
        <div className="heading">
          <div><h1>PR operations</h1><p>Review. Fix. Approve. Ship.</p></div>
          {token && <button onClick={reload}>Refresh</button>}
        </div>
        {!token ? (
          <form className="connect panel" onSubmit={connect}>
            <h2>Connect to the dashboard</h2>
            <label htmlFor="token">Dashboard token</label>
            <div className="form-row"><input id="token" autoComplete="off" type="password" required value={draft} onChange={event => setDraft(event.target.value)} /><button className="primary">Connect</button></div>
          </form>
        ) : (
          <>
            {failure && <div className="notice" role="alert">{failure}</div>}
            {activity && activity.alerts.length > 0 && <section className="notice job-alerts" aria-label="Job notifications">
              <p role="status">{activity.alerts.length === 1 ? 'One job now needs attention.' : `${activity.alerts.length} jobs now need attention.`}</p>
              <div>
                <button onClick={() => { setQuery(''); setFilter('attention'); setSelected(activity.alerts[0].id) }}>View jobs</button>
                <button onClick={() => setActivity(previous => previous && { ...previous, alerts: [] })}>Dismiss</button>
              </div>
            </section>}
            {jobs && <section aria-label="Job summary" className="summary">
              <Stat name="Recent jobs" number={jobs.length} />
              <Stat name="Queued or running" number={jobs.filter(job => active.has(job.state)).length} />
              <Stat name="Succeeded" number={jobs.filter(job => job.state === 'succeeded').length} />
              <Stat name="Needs attention" number={jobs.filter(job => attention.has(job.state)).length} />
            </section>}
            <section className="panel activity" aria-labelledby="activity">
              <div className="toolbar">
                <h2 id="activity">Job activity</h2>
                <div className="filters">
                  <input aria-label="Search jobs" placeholder="Repository, PR, SHA, action" type="search" value={query} onChange={event => setQuery(event.target.value)} />
                  <select aria-label="Filter job status" value={filter} onChange={event => setFilter(event.target.value)}>
                    <option value="all">All states</option><option value="active">Queued or running</option>
                    <option value="succeeded">Succeeded</option><option value="attention">Needs attention</option>
                    <option value="skipped">Skipped</option><option value="cancelled">Cancelled</option>
                  </select>
                </div>
              </div>
              {visible?.length ? <div className="table-scroll"><table>
                <thead><tr><th scope="col">Pull request</th><th scope="col">Action</th><th scope="col">Status</th><th scope="col">Updated</th></tr></thead>
                <tbody>{visible.map(job => <tr key={job.id}>
                  <td><button className="row-link" aria-expanded={job.id === selected} onClick={() => setSelected(selected === job.id ? null : job.id)}>{job.repository} <strong>#{job.pr}</strong></button><code>{job.head.slice(0, 12)}</code></td>
                  <td className="intent">{job.intent}</td><td><Status state={job.state} /></td>
                  <td><time dateTime={new Date(job.updated_at * 1000).toISOString()}>{time(job.updated_at)}</time></td>
                </tr>)}</tbody>
              </table></div> : <p className="empty" role="status">{visible ? 'No jobs match these filters.' : failure ? 'Job data unavailable.' : 'Loading jobs…'}</p>}
            </section>
            {current && <Detail key={current.id} job={current} token={token} close={() => setSelected(null)} />}
          </>
        )}
      </main>
    </>
  )
}

function Stat({ name, number }: { name: string; number: number }) {
  return <div className="stat panel"><span>{name}</span><strong>{number}</strong></div>
}

function Status({ state }: { state: string }) {
  return <span className={'state state-' + state}>{label(state)}</span>
}

function Detail({ job, token, close }: { job: Job; token: string; close: () => void }) {
  const [data, setData] = useState<Audit | null>(null)
  const [error, setError] = useState('')
  useEffect(() => {
    const controller = new AbortController()
    get<Audit>('/api/jobs/' + encodeURIComponent(job.id), token, controller.signal).then(result => {
      setData(result)
      setError('')
    }).catch(failure => {
      if (!controller.signal.aborted) setError((failure as Error).message)
    })
    return () => controller.abort()
  }, [job.id, job.updated_at, token])
  return (
    <aside className="detail panel" aria-labelledby="detail-title">
      <div className="toolbar"><div><h2 id="detail-title">{job.repository} #{job.pr}</h2><code>{job.head}</code></div><button onClick={close}>Close</button></div>
      <div className="detail-content">
        <p className="detail-status"><Status state={job.state} /> <span>Attempt {job.attempt}</span></p>
        {job.outcome && <p>{job.outcome}</p>}
        {error && <p role="alert">{error}</p>}
        {!data && !error && <p role="status">Loading decision…</p>}
        {data && <>
          {data.spec.actor && <p>Requested by {data.spec.actor}</p>}
          {data.spec.failed_check && <p>Failed check · {data.spec.failed_check}</p>}
          {data.report?.review && <section><h3>Review</h3><p>{data.report.review.summary}</p>
            {data.report.review.findings.map((finding, index) => <article className="finding" key={index}><code>{finding.path}:{finding.line}</code><strong>{finding.severity}</strong><p>{finding.message}</p></article>)}
          </section>}
          {data.report?.verification && <section><h3>Independent verification</h3><p>{label(data.report.verification.risk)} risk · {data.report.verification.rationale}</p></section>}
          {data.report?.repair_explanation && <section><h3>Repair</h3><code>{data.report.path}</code><p>{data.report.repair_explanation}</p></section>}
          {data.mutations.length > 0 && <section><h3>GitHub writes</h3><ul>{data.mutations.map(item =>
            <li key={item.operation}>{item.operation} · {item.state} · {time(item.created_at)} {item.result_head && <code>{item.result_head}</code>}</li>)}</ul></section>}
        </>}
      </div>
    </aside>
  )
}

const root = document.getElementById('root')
if (root) createRoot(root).render(<App />)
