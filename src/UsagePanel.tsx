import { useEffect, useMemo, useRef, useState } from 'react';
import { usageStats } from './api';
import type { AccountSummary, UsageStatsOut } from './types';

interface Props {
  accounts: AccountSummary[];
  labelOf: (uid: string) => string;
  onClose: () => void;
}

const RANGES = [7, 30, 90] as const;

function fmtInt(n: number): string {
  return Math.round(Number(n) || 0).toLocaleString('zh-CN');
}

function fmtCredit(v: number): string {
  return (Number(v) || 0).toLocaleString('zh-CN', {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  });
}

function errText(e: unknown): string {
  if (typeof e === 'string') return e;
  if (e && typeof e === 'object' && 'message' in e) return String((e as { message: unknown }).message);
  return String(e);
}

interface DayRow {
  date: string;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  total: number;
  credit: number;
}

interface ModelRow {
  model: string;
  tokens: number;
  credit: number;
  calls: number;
}

interface AccountRow {
  uid: string;
  label: string;
  tokens: number;
  credit: number;
  tokenCalls: number;
  creditCalls: number;
}

export default function UsagePanel({ accounts, labelOf, onClose }: Props) {
  const [days, setDays] = useState(7);
  const [uid, setUid] = useState('');
  const [nonce, setNonce] = useState(0);
  const [data, setData] = useState<UsageStatsOut | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const seq = useRef(0);

  useEffect(() => {
    let cancelled = false;
    const my = ++seq.current;
    setLoading(true);
    setError('');
    setData(null);
    usageStats(days, uid || null)
      .then((r) => {
        if (!cancelled && my === seq.current) {
          setData(r);
          setLoading(false);
        }
      })
      .catch((e) => {
        if (!cancelled && my === seq.current) {
          setError(errText(e));
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [days, uid, nonce]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const dailyRows = useMemo<DayRow[]>(() => {
    if (!data) return [];
    const map = new Map<string, DayRow>();
    const ensure = (date: string): DayRow => {
      let r = map.get(date);
      if (!r) {
        r = { date, input: 0, output: 0, cache_read: 0, cache_write: 0, total: 0, credit: 0 };
        map.set(date, r);
      }
      return r;
    };
    for (const d of data.token.daily) {
      const r = ensure(d.date);
      r.input += d.input;
      r.output += d.output;
      r.cache_read += d.cache_read;
      r.cache_write += d.cache_write;
      r.total += d.total;
    }
    for (const d of data.credit.daily) {
      const r = ensure(d.date);
      r.credit += d.credit;
    }
    return [...map.values()].sort((a, b) => b.date.localeCompare(a.date));
  }, [data]);

  const modelRows = useMemo<ModelRow[]>(() => {
    if (!data) return [];
    const map = new Map<string, ModelRow>();
    for (const m of data.token.models) {
      map.set(m.model, { model: m.model, tokens: m.total, credit: 0, calls: m.calls });
    }
    for (const m of data.credit.models) {
      const r = map.get(m.model) ?? { model: m.model, tokens: 0, credit: 0, calls: 0 };
      r.credit += m.credit;
      r.calls += m.requests;
      map.set(m.model, r);
    }
    return [...map.values()]
      .filter((r) => r.tokens > 0 || r.credit > 0)
      .sort((a, b) => b.credit - a.credit || b.tokens - a.tokens)
      .slice(0, 12);
  }, [data]);

  const accountRows = useMemo<AccountRow[]>(() => {
    if (!data) return [];
    const map = new Map<string, AccountRow>();
    const ensure = (id: string): AccountRow => {
      let r = map.get(id);
      if (!r) {
        r = { uid: id, label: labelOf(id) || id.slice(0, 8), tokens: 0, credit: 0, tokenCalls: 0, creditCalls: 0 };
        map.set(id, r);
      }
      return r;
    };
    for (const a of accounts) {
      if (!uid || a.uid === uid) ensure(a.uid);
    }
    for (const t of data.token.accounts) {
      const r = ensure(t.uid);
      r.tokens += t.total;
      r.tokenCalls += t.calls;
    }
    for (const c of data.credit.accounts) {
      const r = ensure(c.uid);
      r.credit += c.credit;
      r.creditCalls += c.requests;
    }
    for (const f of data.credit.failures) ensure(f.uid);
    return [...map.values()].sort((a, b) => b.credit - a.credit || b.tokens - a.tokens);
  }, [data, accounts, uid, labelOf]);

  const summaryLabel = uid ? labelOf(uid) || uid.slice(0, 8) : '全部账号';
  const tokenTotals = data?.token.totals;
  const creditTotals = data?.credit.totals;

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal usage-modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-head">
          <h2>用量统计</h2>
          <p>积分来自官方用量接口 · Token 来自本机会话记录</p>
        </div>
        <div className="modal-body usage-body">
          <div className="usage-toolbar">
            <div className="usage-ranges" role="group" aria-label="统计周期">
              {RANGES.map((r) => (
                <button
                  key={r}
                  className={`usage-range-btn ${days === r ? 'on' : ''}`}
                  onClick={() => setDays(r)}
                  disabled={loading}
                >
                  近 {r} 天
                </button>
              ))}
            </div>
            <select
              className="field-input usage-account"
              value={uid}
              onChange={(e) => setUid(e.target.value)}
              disabled={loading}
              aria-label="选择账号"
            >
              <option value="">全部账号</option>
              {accounts.map((a) => (
                <option key={a.uid} value={a.uid}>
                  {labelOf(a.uid) || a.uid.slice(0, 8)}
                </option>
              ))}
            </select>
            <button
              className="btn sm"
              onClick={() => setNonce((n) => n + 1)}
              disabled={loading}
              title="重新扫描本机会话并重新查询官方用量"
            >
              {loading ? '统计中…' : '重新统计'}
            </button>
          </div>

          {loading && (
            <div className="usage-loading">
              <span className="usage-spinner" />
              正在扫描本机会话并查询积分用量（{summaryLabel} · 近 {days} 天）…
            </div>
          )}
          {error && <p className="oauth-error">统计失败：{error}</p>}

          {!loading && !error && data && tokenTotals && creditTotals && (
            <>
              <div className="usage-scope">
                {summaryLabel} · 近 {days} 天
              </div>
              <section className="usage-cards">
                <div className="usage-card emphasis">
                  <span>积分消耗</span>
                  <strong>{fmtCredit(creditTotals.credit)}</strong>
                  <em>{fmtInt(creditTotals.requests)} 次请求</em>
                </div>
                <div className="usage-card">
                  <span>Tokens 合计</span>
                  <strong>{fmtInt(tokenTotals.total)}</strong>
                  <em>{fmtInt(tokenTotals.calls)} 条用量记录</em>
                </div>
                <div className="usage-card">
                  <span>输入</span>
                  <strong>{fmtInt(tokenTotals.input)}</strong>
                </div>
                <div className="usage-card">
                  <span>输出</span>
                  <strong>{fmtInt(tokenTotals.output)}</strong>
                </div>
                <div className="usage-card">
                  <span>缓存读</span>
                  <strong>{fmtInt(tokenTotals.cache_read)}</strong>
                </div>
                <div className="usage-card">
                  <span>缓存写</span>
                  <strong>{fmtInt(tokenTotals.cache_write)}</strong>
                </div>
              </section>

              {data.credit.failures.length > 0 && (
                <div className="usage-warn" role="status">
                  <strong>有 {data.credit.failures.length} 个账号未取到积分用量：</strong>
                  <ul>
                    {data.credit.failures.map((f) => (
                      <li key={f.uid}>
                        {labelOf(f.uid) || f.uid.slice(0, 8)}：{f.error}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              <section className="usage-section">
                <h3>每日用量</h3>
                <div className="usage-table-wrap">
                  <table className="usage-table">
                    <thead>
                      <tr>
                        <th>日期</th>
                        <th>输入</th>
                        <th>输出</th>
                        <th>缓存读</th>
                        <th>缓存写</th>
                        <th>合计 Tokens</th>
                        <th>积分</th>
                      </tr>
                    </thead>
                    <tbody>
                      {dailyRows.map((r) => (
                        <tr key={r.date}>
                          <td className="usage-date">{r.date}</td>
                          <td>{fmtInt(r.input)}</td>
                          <td>{fmtInt(r.output)}</td>
                          <td>{fmtInt(r.cache_read)}</td>
                          <td>{fmtInt(r.cache_write)}</td>
                          <td>{fmtInt(r.total)}</td>
                          <td className={r.credit > 0 ? 'usage-credit' : ''}>{fmtCredit(r.credit)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </section>

              <div className="usage-cols">
                <section className="usage-section">
                  <h3>模型排行</h3>
                  {modelRows.length === 0 ? (
                    <p className="usage-empty">这段时间没有可用的模型用量记录</p>
                  ) : (
                    <table className="usage-table usage-rank">
                      <thead>
                        <tr>
                          <th>模型</th>
                          <th>积分</th>
                          <th>Tokens</th>
                        </tr>
                      </thead>
                      <tbody>
                        {modelRows.map((r) => (
                          <tr key={r.model}>
                            <td className="usage-model" title={r.model}>{r.model}</td>
                            <td>{fmtCredit(r.credit)}</td>
                            <td>{fmtInt(r.tokens)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  )}
                </section>

                <section className="usage-section">
                  <h3>账号排行</h3>
                  {accountRows.length === 0 ? (
                    <p className="usage-empty">没有账号用量</p>
                  ) : (
                    <table className="usage-table usage-rank">
                      <thead>
                        <tr>
                          <th>账号</th>
                          <th>积分</th>
                          <th>Tokens</th>
                        </tr>
                      </thead>
                      <tbody>
                        {accountRows.map((r) => (
                          <tr key={r.uid}>
                            <td className="usage-model" title={r.uid}>{r.label}</td>
                            <td>{fmtCredit(r.credit)}</td>
                            <td>{fmtInt(r.tokens)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  )}
                </section>
              </div>

              <p className="usage-note">
                Token 来自本机会话记录（按会话归属账号统计，整行重复记录已去重）；积分来自官方用量接口，以服务端账单为准。
              </p>
            </>
          )}
        </div>
        <div className="modal-foot">
          <button className="btn" onClick={onClose}>
            关闭
          </button>
        </div>
      </div>
    </div>
  );
}
