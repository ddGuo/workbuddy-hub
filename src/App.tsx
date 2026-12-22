import { useEffect, useMemo, useRef, useState, type MouseEvent as ReactMouseEvent } from 'react';
import { listen } from '@tauri-apps/api/event';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { getCurrentWindow } from '@tauri-apps/api/window';
import TaskDetail from './TaskDetail';
import UsagePanel from './UsagePanel';
import {
  autostartGet,
  autostartSet,
  checkinOverview,
  checkinRun,
  checkinSetAuto,
  authState,
  creditsOverview,
  creditsRefresh,
  probeModel,
  exportCredentials,
  setClientExe,
  deleteAccount,
  importCredentials,
  syncAccounts,
  checkUpdate,
  openUrl,
  describeError,
  isTauri,
  listAccounts,
  listTasks,
  openClient,
  openFolder,
  oauthCancel,
  oauthOpen,
  oauthPoll,
  oauthStart,
  probe,
  profilesOverview,
  scanLimits,
  switchApply,
  switchPlan,
  unifyApply,
  unifyPlan,
  unifyRollback,
  unifyStatus,
} from './api';
import { version as appVersion } from '../package.json';
import appIcon from './assets/app-icon.png';
import { applyTheme, loadThemeMode, saveThemeMode, type ThemeMode } from './theme';
import type {
  Account,
  AccountSummary,
  AutoUnifyResult,
  CheckinStore,
  LimitSignal,
  Ownership,
  AuthState,
  CreditStore,
  LimitAlert,
  Probe,
  UpdateInfo,
  ProfileStore,
  SwitchPlan,
  TaskRow,
  UnifyPlan,
} from './types';

const fmtInt = (n: number) => Math.round(n).toLocaleString('zh-CN');

/** 切号重启客户端后，建议等待任务与上下文同步的时长（秒）。 */
const SYNC_WAIT_SECONDS = 20;

/** 切换账号相关弹窗里的醒目提示：重启 WorkBuddy 后要等约 20 秒同步任务和上下文。 */
function SyncWaitNotice({ compact = false }: { compact?: boolean }) {
  return (
    <div className={`sync-wait-card${compact ? ' compact' : ''}`} role="note">
      <span className="sync-wait-icon" aria-hidden="true">
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <circle cx="12" cy="12" r="8.5" />
          <path d="M12 7.5v5l3.2 1.9" />
        </svg>
      </span>
      <div className="sync-wait-copy">
        <strong>
          重启后请等待约 <em>{SYNC_WAIT_SECONDS} 秒</em>
        </strong>
        <p>
          hub 重启 WorkBuddy 后，需要约 {SYNC_WAIT_SECONDS} 秒让任务和上下文完成同步。
          请稍候，等同步完成后再继续操作。
        </p>
      </div>
    </div>
  );
}

/** 客户端重启时会短暂锁库，读失败了退避重试几次 */
async function retryRead<T>(fn: () => Promise<T>, times = 4, wait = 500): Promise<T | null> {
  for (let i = 0; i < times; i += 1) {
    try {
      return await fn();
    } catch {
      if (i === times - 1) return null;
      await new Promise((r) => setTimeout(r, wait));
    }
  }
  return null;
}

/** 积分可能带小数，最多保留一位 */
const fmtCredit = (n: number) =>
  (Math.round(n * 10) / 10).toLocaleString('zh-CN', { maximumFractionDigits: 1 });

const STATUS_LABEL: Record<string, string> = {
  working: '进行中',
  completed: '已完成',
  error: '失败',
  pending: '待处理',
  planning: '规划中',
  archived: '已归档',
};

const THEMES: { key: ThemeMode; icon: string; label: string }[] = [
  { key: 'system', icon: '◐', label: '跟随系统' },
  { key: 'light', icon: '☀', label: '浅色' },
  { key: 'dark', icon: '☾', label: '深色' },
];

interface DialogPayload {
  kind: 'switch' | 'unify';
  target: string;
  targetShort: string;
  switchPlan?: SwitchPlan;
  unifyPlan?: UnifyPlan;
}

function fmtTime(sec: number): string {
  if (!sec) return '—';
  const d = new Date(sec * 1000);
  const now = new Date();
  const pad = (n: number) => String(n).padStart(2, '0');
  if (d.toDateString() === now.toDateString()) {
    return `今天 ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }
  return `${d.getMonth() + 1}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function fmtDate(sec: number): string {
  if (!sec) return '—';
  const d = new Date(sec * 1000);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** 剩余时长：45 分钟 / 2 小时 10 分。 */
function fmtLeft(sec: number): string {
  if (sec <= 0) return '即将恢复';
  const m = Math.ceil(sec / 60);
  if (m < 60) return `${m} 分钟`;
  const h = Math.floor(m / 60);
  const rest = m % 60;
  return rest ? `${h} 小时 ${rest} 分` : `${h} 小时`;
}

function shortPath(p: string): string {
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts.length > 2 ? `…/${parts.slice(-2).join('/')}` : p;
}

/** 本地日期，和 hub 侧 `format_date` 对齐（都是 UTC+8 机器上的本地日）。 */
function todayStr(): string {
  const d = new Date();
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** 由 uid 派生一个稳定的头像色相，同一账号每次都是同一个颜色。 */
function avatarStyle(uid: string) {
  let h = 0;
  for (let i = 0; i < uid.length; i++) h = (h * 31 + uid.charCodeAt(i)) % 360;
  return {
    background: `linear-gradient(135deg, hsl(${h} 68% 58%), hsl(${(h + 46) % 360} 72% 46%))`,
  };
}

/** 归集把 sessions.user_id 改成了当前账号；展示时按 ownership 里保存的原始归属分组。 */
function ownerUidOf(ownership: Ownership | null, task: TaskRow): string {
  return ownership?.sessions?.[task.id] ?? task.uid;
}

export default function App() {
  const [tasks, setTasks] = useState<TaskRow[]>([]);
  const [accounts, setAccounts] = useState<AccountSummary[]>([]);
  const [current, setCurrent] = useState('');
  const [info, setInfo] = useState<Probe | null>(null);
  const [ownership, setOwnership] = useState<Ownership | null>(null);
  const [query, setQuery] = useState('');
  const [statusFilter, setStatusFilter] = useState<string>('all');
  const [groupBy, setGroupBy] = useState<'account' | 'time'>('account');
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [dialog, setDialog] = useState<DialogPayload | null>(null);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState('');
  const [toast, setToast] = useState<{ kind: 'ok' | 'err'; text: string } | null>(null);
  // 切号成功、客户端重启后：在任务区保留一条醒目的 20 秒同步等待提示（带倒计时）。
  const [syncNotice, setSyncNotice] = useState<{ target: string; until: number } | null>(() => {
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('switched') !== '1') return null;
    return { target: '138****0001', until: Date.now() + SYNC_WAIT_SECONDS * 1000 };
  });
  const [nowTick, setNowTick] = useState(() => Date.now());
  const [detail, setDetail] = useState<TaskRow | null>(null);
  const [limits, setLimits] = useState<LimitSignal[]>([]);
  const [limitMuted, setLimitMuted] = useState(false);
  const [autostart, setAutostart] = useState(false);
  const [themeMode, setThemeMode] = useState<ThemeMode>(() => loadThemeMode());
  const [checkin, setCheckin] = useState<CheckinStore | null>(null);
  const [profiles, setProfiles] = useState<ProfileStore | null>(null);
  const [auth, setAuth] = useState<AuthState | null>(null);
  const [credits, setCredits] = useState<CreditStore | null>(null);
  const [alert, setAlert] = useState<LimitAlert | null>(() => {
    // 浏览器预览用：?alert=1 直接展示右下角提醒
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('alert') !== '1') return null;
    const now = Math.floor(Date.now() / 1000);
    return {
      signal: {
        session_id: 'preview',
        uid: '128a8f9c-9167-46e5-86e7-a61fa5e766ce',
        message: '429 您的使用量已超出频率限制，将在之后重置，您也可以切换其他模型继续使用。',
        kind: 'model',
        model: 'deepseek-v4.1-flash',
        reset_at: now + 1800,
        detected_at: now,
      },
      next_uid: '438b979e-2c4f-4b21-983c-d2e0081ce5b5',
    };
  });
  const [quickSwitching, setQuickSwitching] = useState<string | null>(null);
  const [probing, setProbing] = useState(false);
  const [delTarget, setDelTarget] = useState<{ uid: string; short_uid: string } | null>(() => {
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('del') !== '1') return null;
    return { uid: '4dba68a4-797f-4a97-a7e0-a23b261a3d48', short_uid: '4dba68a4' };
  });
  const [delBusy, setDelBusy] = useState(false);
  const [usageOpen, setUsageOpen] = useState(false);
  const [oauthLogin, setOauthLogin] = useState<{
    loginId: string;
    url: string;
    expiresAt: number;
    error: string | null;
    busy: boolean;
  } | null>(null);
  const [credModal, setCredModal] = useState<{
    mode: 'export' | 'import';
    path: string;
    password: string;
    confirm: string;
    busy: boolean;
  } | null>(() => {
    // 浏览器预览用：?cred=1
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('cred') !== '1') return null;
    return {
      mode: 'export',
      path: 'D:////workbuddy-hub-credentials.json',
      password: '',
      confirm: '',
      busy: false,
    };
  });
  const [hoverTip, setHoverTip] = useState<{
    text: string;
    left: number;
    top: number;
  } | null>(() => {
    // 浏览器预览用：?tip=1 展示悬停提示
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('tip') !== '1') return null;
    return {
      text:
        'glm-5.2 · 今天 14:38 限流 · 今天 15:04 恢复（剩 24 分钟）\n' +
        '账号额度 · 今天 14:20 限流 · 未给出恢复时间',
      left: 250,
      top: 120,
    };
  });
  const [cardsOpen, setCardsOpen] = useState(
    () => localStorage.getItem('hub.cardsOpen') !== '0',
  );
  const [maximized, setMaximized] = useState(false);
  const [checkinBusy, setCheckinBusy] = useState(false);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(() => {
    // 浏览器预览用：?update=1 直接展示更新弹窗
    if (isTauri) return null;
    if (new URLSearchParams(window.location.search).get('update') !== '1') return null;
    return {
      current: '0.1.25',
      latest: 'v0.1.26',
      has_update: true,
      url: 'https://github.com/ddGuo/workbuddy-hub/releases/',
      published_at: '2026-12-02T09:00:00Z',
      notes:
        '## 预览用更新说明\n\n- 顶部新增「检查更新」\n- 启动 10 秒后静默检查一次\n- 网络不通只提示一句，不影响任何功能',
      error: '',
    };
  });
  const [updateOpen, setUpdateOpen] = useState(
    () =>
      !isTauri &&
      new URLSearchParams(window.location.search).get('update') === '1',
  );
  const [updateBusy, setUpdateBusy] = useState(false);
  const [checkinStep, setCheckinStep] = useState('');
  const progressRef = useRef<(() => void) | null>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const loadSeq = useRef(0);

  // 主题：写 data-theme，选「跟随系统」时监听系统变化
  useEffect(() => {
    applyTheme(themeMode);
  }, [themeMode]);

  useEffect(() => {
    if (themeMode !== 'system' || !window.matchMedia) return;
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    const onChange = () => applyTheme('system');
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, [themeMode]);

  function chooseTheme(mode: ThemeMode) {
    setThemeMode(mode);
    saveThemeMode(mode);
  }

  // 切换过程中后端会逐步推进度，这里订阅下来显示，
  // 避免用户对着没有反馈的按钮干等十几秒。
  useEffect(() => {
    if (!isTauri) return;
    const un1 = listen<string>('switch-progress', (e) => setProgress(e.payload));
    const un2 = listen<string>('checkin-progress', (e) => setCheckinStep(e.payload));
    const un3 = listen<ProfileStore>('profiles-updated', (e) => setProfiles(e.payload));
    // 客户端登录新账号后，后台会存进账号库并推这个事件
    const un4 = listen<string>('accounts-updated', () => {
      listAccounts().then(setAccounts).catch(() => {});
    });
    // 客户端登录/重新登录/刷新令牌后：后端已同步最新令牌并清掉旧失效标记。
    // 这里立刻重读账号、签到、积分与资料，避免界面继续显示上一份「已过期/登录失效」。
    const unAuth = listen<string>('auth-changed', (e) => {
      const changedUid = e.payload || null;
      listAccounts().then(setAccounts).catch(() => {});
      checkinOverview().then(setCheckin).catch(() => {});
      creditsOverview().then(setCredits).catch(() => {});
      profilesOverview().then(setProfiles).catch(() => {});
      // 令牌已更新：只对该账号主动拉一次积分，实时确认它是否真的仍可用。
      // 不在这里全量刷新所有账号（每个账号一次网络请求，代价大）。
      creditsRefresh(changedUid ?? undefined).then(setCredits).catch(() => {});
    });
    // 登录新账号成功后，后台会自动把本地任务归集到当前账号名下。
    // 这里刷新任务列表/原始归属，并告诉用户自动同步完成了多少条。
    const unAutoUnify = listen<AutoUnifyResult>('auto-unify', (e) => {
      const r = e.payload;
      if (r.ok) {
        const parts: string[] = [];
        if (r.updated_rows > 0 || r.updated_space_rows === 0) {
          parts.push(`${r.updated_rows} 条任务`);
        }
        if (r.updated_space_rows > 0) parts.push(`${r.updated_space_rows} 个分组`);
        setToast({
          kind: 'ok',
          text: `登录成功，已自动同步 ${parts.join('、')} 到 ${r.target_label || r.target_uid.slice(0, 8)}`,
        });
      } else {
        setToast({ kind: 'err', text: `登录成功，但自动同步任务失败：${r.error || '未知错误'}` });
      }
      void load();
    });
    // 后台签到/积分刷新完成后推一次整份记录
    const un5 = listen<CheckinStore>('checkin-updated', (e) => setCheckin(e.payload));
    const un6 = listen<CreditStore>('credits-updated', (e) => setCredits(e.payload));
    // 后台每 5 秒扫一次会话，发现新限流立刻提醒
    const un8 = listen<UpdateInfo>('update-available', (e) => {
      // 启动时的静默检查：只亮标记 + 一条轻提示，不打开任何弹窗
      setUpdateInfo(e.payload);
      setToast({ kind: 'ok', text: `发现新版本 ${e.payload.latest}` });
    });
    const un7 = listen<LimitAlert>('limit-detected', (e) => {
      setLimits((prev) => {
        const rest = prev.filter(
          (l) =>
            !(
              l.session_id === e.payload.signal.session_id &&
              l.detected_at === e.payload.signal.detected_at
            ),
        );
        return [e.payload.signal, ...rest];
      });
      // 窗口在托盘里时不弹卡片：看不见，而且系统通知已经发过了。
      // 回来时列表上方的限流提示照样在。
      if (document.visibilityState !== 'visible') return;
      setAlert(e.payload);
    });
    progressRef.current = () => {
      void un1.then((f) => f());
      void un2.then((f) => f());
      void un3.then((f) => f());
      void un4.then((f) => f());
      void unAuth.then((f) => f());
      void unAutoUnify.then((f) => f());
      void un5.then((f) => f());
      void un6.then((f) => f());
      void un7.then((f) => f());
      void un8.then((f) => f());
    };
    return () => {
      progressRef.current?.();
      progressRef.current = null;
    };
  }, []);

  // 慢命令单独一批：首屏不等它们，失败也不影响账号和任务
  async function loadSecondary(seq: number) {
    const [p, o, lim, auto, ck, pf, cr] = await Promise.allSettled([
      probe(),
      unifyStatus(),
      scanLimits(),
      autostartGet(),
      checkinOverview(),
      profilesOverview(),
      creditsOverview(),
    ]);
    if (seq !== loadSeq.current) return;
    if (p.status === 'fulfilled') setInfo(p.value);
    if (o.status === 'fulfilled') setOwnership(o.value);
    if (lim.status === 'fulfilled') setLimits(lim.value);
    if (auto.status === 'fulfilled') setAutostart(auto.value);
    if (ck.status === 'fulfilled') setCheckin(ck.value);
    if (pf.status === 'fulfilled') setProfiles(pf.value);
    if (cr.status === 'fulfilled') setCredits(cr.value);
  }

  async function load() {
    const seq = ++loadSeq.current;
    setLoading(true);
    setError(null);
    try {
      // 首批只读本地文件：账号与任务先出来
      const nextAuth = await authState();
      // 账号库里可能还没有当前账号：存一份，并把旧版 DSH 的存档导进来
      if (nextAuth.logged_in) {
        const r = await syncAccounts().catch(() => null);
        if (r && r.imported > 0) {
          setToast({ kind: 'ok', text: `已从旧账号库导入 ${r.imported} 个账号` });
        }
      }
      const [t, a] = await Promise.all([retryRead(listTasks), retryRead(listAccounts)]);
      if (seq !== loadSeq.current) return;

      if (t) setTasks(t);
      else setError('读取任务失败，请稍后重试');
      if (a) setAccounts(a);

      setAuth(nextAuth);
      setCurrent(nextAuth.current_uid ?? '');

      // 调试 / 截图用：?task=<id 前缀> 直接打开某条任务的详情
      const openId = new URLSearchParams(window.location.search).get('task');
      if (openId && t) {
        const hit = t.find((x) => x.id.startsWith(openId));
        if (hit) setDetail(hit);
      }
    } finally {
      if (seq === loadSeq.current) setLoading(false);
    }
    void loadSecondary(seq);
  }

  /** 无感登录：走官方 OAuth state，不经过客户端的「登录其他账号」，不注销旧号。 */
  async function startOAuthLogin() {
    setOauthLogin({ loginId: '', url: '', expiresAt: 0, error: null, busy: true });
    try {
      const r = await oauthStart();
      setOauthLogin({
        loginId: r.login_id,
        url: r.verification_uri,
        expiresAt: Date.now() + r.expires_in * 1000,
        error: null,
        busy: false,
      });
    } catch (e) {
      setOauthLogin(null);
      setToast({ kind: 'err', text: describeError(e).text });
    }
  }

  async function cancelOAuthLogin() {
    const cur = oauthLogin;
    setOauthLogin(null);
    if (cur?.loginId) {
      try {
        await oauthCancel(cur.loginId);
      } catch {
        /* 本地状态已清，忽略 */
      }
    }
  }

  async function reopenOAuthPage() {
    if (!oauthLogin?.loginId) return;
    try {
      await oauthOpen(oauthLogin.loginId);
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    }
  }

  // 无感登录轮询：浏览器完成授权后自动入账号库，不修改当前 WorkBuddy 登录。
  useEffect(() => {
    if (!oauthLogin || oauthLogin.busy || oauthLogin.error) return;
    const { loginId, expiresAt } = oauthLogin;
    let cancelled = false;
    let timer = 0;
    let failures = 0;
    const tick = async () => {
      if (cancelled) return;
      if (Date.now() > expiresAt) {
        setOauthLogin((prev) =>
          prev && prev.loginId === loginId
            ? { ...prev, error: '登录已超时，请关闭后重新点击「登录新账号」' }
            : prev,
        );
        return;
      }
      try {
        const r = await oauthPoll(loginId);
        if (cancelled) return;
        failures = 0;
        if (r.status === 'done' && r.account) {
          const a = r.account;
          const name = a.label || a.nickname || a.uid.slice(0, 8);
          setOauthLogin(null);
          setToast({
            kind: 'ok',
            text: `已添加账号 ${name}，可点「切换」使用${a.warning ? `（${a.warning}）` : ''}`,
          });
          await load();
          return;
        }
        if (r.status === 'error') {
          setOauthLogin((prev) =>
            prev && prev.loginId === loginId ? { ...prev, error: r.error || '登录失败' } : prev,
          );
          return;
        }
        timer = window.setTimeout(() => void tick(), 1500);
      } catch (e) {
        failures += 1;
        if (failures >= 5) {
          setOauthLogin((prev) =>
            prev && prev.loginId === loginId
              ? { ...prev, error: describeError(e).text || '查询登录状态失败' }
              : prev,
          );
          return;
        }
        timer = window.setTimeout(() => void tick(), 2000 + failures * 500);
      }
    };
    timer = window.setTimeout(() => void tick(), 1200);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [oauthLogin?.loginId, oauthLogin?.busy, oauthLogin?.error]);

  useEffect(() => {
    void load();
    // 浏览器预览用：?switch=1 直接展示切号确认弹窗（带 20 秒同步等待提示）
    if (!isTauri && new URLSearchParams(window.location.search).get('switch') === '1') {
      void (async () => {
        try {
          const uid = '128a8f9c-9167-46e5-86e7-a61fa5e766ce';
          const [sp, up] = await Promise.all([switchPlan(uid), unifyPlan(uid)]);
          setDialog({ kind: 'switch', target: uid, targetShort: '138****0001', switchPlan: sp, unifyPlan: up });
        } catch {
          /* 预览失败不影响页面 */
        }
      })();
    }
  }, []);

  // 客户端同步任务是异步的：切号/登录后本地库会晚几秒才有数据。
  // 前台每 20 秒轻量重读一次，避免一直停在空列表。
  useEffect(() => {
    if (!isTauri) return;
    const id = window.setInterval(() => {
      if (document.visibilityState !== 'visible') return;
      listTasks().then(setTasks).catch(() => {});
    }, 20000);
    return () => window.clearInterval(id);
  }, []);

  // 去客户端登录后切回来，登录态要自动恢复
  useEffect(() => {
    if (!isTauri) return;
    let timer = 0;
    // 从托盘/其他窗口切回 hub：不仅刷新任务列表，也要重新读一遍账号状态。
    // 旧实现只重读 tasks/auth/accounts，checkin/credits/profiles 停留在上一次
    // 的「登录失效 / 凭据已过期」，用户重新登录后回到 hub 仍然显示过期。
    const refreshAll = () => {
      void (async () => {
        const next = await authState();
        setAuth(next);
        setCurrent(next.current_uid ?? '');
        if (next.logged_in) {
          await syncAccounts().catch(() => {});
          listAccounts().then(setAccounts).catch(() => {});
        }
        listTasks().then(setTasks).catch(() => {});
        checkinOverview().then(setCheckin).catch(() => {});
        creditsOverview().then(setCredits).catch(() => {});
        profilesOverview().then(setProfiles).catch(() => {});
        // 只对当前登录账号主动确认一次积分；其余账号读本地缓存，
        // 后台每 10 分钟本来就会全量刷新，避免每次切回窗口都发 7 个请求。
        if (next.logged_in && next.current_uid) {
          creditsRefresh(next.current_uid).then(setCredits).catch(() => {});
        }
        scanLimits().then(setLimits).catch(() => {});
      })();
    };
    const onFocus = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(refreshAll, 500);
    };
    const onVisible = () => {
      if (document.visibilityState === 'visible') onFocus();
    };
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onVisible);
      window.clearTimeout(timer);
    };
  }, []);

  useEffect(() => {
    if (!toast) return;
    const id = window.setTimeout(() => setToast(null), 6000);
    return () => window.clearTimeout(id);
  }, [toast]);

  // 切号完成后的 20 秒同步等待提示：每秒刷新倒计时，到点自动收起。
  useEffect(() => {
    if (!syncNotice) return;
    const tick = () => setNowTick(Date.now());
    tick();
    const id = window.setInterval(tick, 1000);
    const left = Math.max(0, syncNotice.until - Date.now());
    const done = window.setTimeout(() => setSyncNotice(null), left + 50);
    return () => {
      window.clearInterval(id);
      window.clearTimeout(done);
    };
  }, [syncNotice]);

  /** 切号成功后的统一收尾：把 20 秒同步等待提示挂出来。 */
  function showSyncNotice(targetLabel: string) {
    setNowTick(Date.now());
    setSyncNotice({ target: targetLabel, until: Date.now() + SYNC_WAIT_SECONDS * 1000 });
  }

  // 自定义标题栏：跟随窗口的还原/最大化状态换图标
  useEffect(() => {
    if (!isTauri) return;
    const win = getCurrentWindow();
    let unlisten: (() => void) | undefined;
    const sync = () => {
      win.isMaximized().then(setMaximized).catch(() => {});
    };
    sync();
    win
      .onResized(sync)
      .then((f) => {
        unlisten = f;
      })
      .catch(() => {});
    return () => unlisten?.();
  }, []);

  // 按 / 直接聚焦搜索，和大多数列表类工具的习惯一致
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement | null;
      const typing =
        !!el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.isContentEditable);
      if (e.key === '/' && !typing) {
        e.preventDefault();
        searchRef.current?.focus();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  // 限流守护目前只做「报告」：每分钟扫一遍失败会话，读到 429 就在列表上方提示。
  useEffect(() => {
    if (!isTauri) return;
    const id = window.setInterval(() => {
      scanLimits()
        .then(setLimits)
        .catch(() => {});
    }, 60_000);
    return () => window.clearInterval(id);
  }, []);

  async function winAction(action: 'min' | 'max' | 'close') {
    if (!isTauri) return;
    const win = getCurrentWindow();
    try {
      if (action === 'min') await win.minimize();
      else if (action === 'max') await win.toggleMaximize();
      else await win.close(); // 关窗走后端逻辑：隐藏到托盘
    } catch (e) {
      setToast({ kind: 'err', text: `窗口操作失败：${String(e)}` });
    }
  }

  // 双击标题栏空白处 = 最大化/还原；点在按钮或输入框上不触发
  function onTitlebarDoubleClick(e: ReactMouseEvent<HTMLElement>) {
    const el = e.target as HTMLElement;
    if (el.closest('button, input, label, .theme-switch, .window-controls')) return;
    void winAction('max');
  }

  async function toggleAutostart(next: boolean) {
    try {
      const v = await autostartSet(next);
      setAutostart(v);
      setToast({ kind: 'ok', text: v ? '已加入开机自启' : '已取消开机自启' });
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    }
  }

  async function doCheckin() {
    setCheckinBusy(true);
    setCheckinStep('正在签到…');
    try {
      const store = await checkinRun();
      setCheckin(store);
      // 签到可能改变剩余积分，顺手刷新一次
      void creditsRefresh().then(setCredits).catch(() => {});
      setToast({ kind: 'ok', text: store.last_summary || '签到完成' });
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    } finally {
      setCheckinBusy(false);
      setCheckinStep('');
    }
  }

  async function toggleAutoCheckin(next: boolean) {
    try {
      setCheckin(await checkinSetAuto(next));
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    }
  }

  // 列表里优先显示手机号（脱敏），没有就昵称，再没有才回退 uid 前缀
  const labelOf = (uid: string, shortUid?: string) => {
    const p = profiles?.profiles?.[uid];
    if (p?.phone) return p.phone;
    if (p?.nickname) return p.nickname;
    return shortUid ?? uid.slice(0, 8);
  };

  const accountMap = useMemo(() => {
    const m = new Map<string, Account>();
    for (const a of accounts) {
      m.set(a.uid, {
        ...a,
        taskCount: tasks.filter((t) => ownerUidOf(ownership, t) === a.uid).length,
        isCurrent: a.uid === current,
      });
    }
    return m;
  }, [accounts, tasks, current, ownership]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return tasks.filter((t) => {
      if (statusFilter !== 'all' && t.status !== statusFilter) return false;
      if (!q) return true;
      const owner = ownerUidOf(ownership, t);
      return (
        t.title.toLowerCase().includes(q) ||
        t.cwd.toLowerCase().includes(q) ||
        t.short_uid.includes(q) ||
        owner.toLowerCase().includes(q) ||
        labelOf(owner).toLowerCase().includes(q)
      );
    });
  }, [tasks, query, statusFilter, ownership, profiles]);

  const grouped = useMemo(() => {
    if (groupBy === 'time') {
      const now = Date.now() / 1000;
      const buckets: [string, (t: TaskRow) => boolean][] = [
        ['今天', (t) => now - t.updated_at < 86400],
        ['最近 7 天', (t) => now - t.updated_at >= 86400 && now - t.updated_at < 604800],
        ['更早', (t) => now - t.updated_at >= 604800],
      ];
      return buckets
        .map(([label, fn]) => ({ key: label, rows: filtered.filter(fn) }))
        .filter((g) => g.rows.length > 0);
    }
    const byUid = new Map<string, TaskRow[]>();
    for (const t of filtered) {
      const owner = ownerUidOf(ownership, t);
      const list = byUid.get(owner) ?? [];
      list.push(t);
      byUid.set(owner, list);
    }
    return [...byUid.entries()]
      .map(([uid, rows]) => ({ key: uid, rows }))
      .sort((a, b) => b.rows.length - a.rows.length);
  }, [filtered, groupBy, ownership]);

  const statusCounts = useMemo(() => {
    const m: Record<string, number> = {};
    for (const t of tasks) m[t.status] = (m[t.status] ?? 0) + 1;
    return m;
  }, [tasks]);

  // 只认 24 小时内的信号：数据库里几个月前的失败任务会一直被扫出来，
  // 那不是「现在被限流」，拿来报警只会让人关掉这个功能。
  const activeLimit = useMemo(() => {
    const now = Date.now() / 1000;
    return (
      limits
        .filter((l) => l.detected_at > 0 && now - l.detected_at < 24 * 3600)
        .sort((a, b) => b.detected_at - a.detected_at)[0] ?? null
    );
  }, [limits]);

  /** uid -> 当前仍在生效的限流（同一模型只留最新一条），界面标记与自动选号共用。 */
  const limitsByUid = useMemo(() => {
    const now = Date.now() / 1000;
    const m = new Map<string, LimitSignal[]>();
    for (const l of limits) {
      if (l.detected_at > 0 && now - l.detected_at >= 24 * 3600) continue;
      if (l.reset_at != null && l.reset_at <= now) continue;
      const key = `${l.kind}:${l.model ?? ''}`;
      const arr = m.get(l.uid) ?? [];
      // 同模型被限流多次时只保留最近一次，避免浮层里刷出一串
      if (!arr.some((x) => `${x.kind}:${x.model ?? ''}` === key)) arr.push(l);
      m.set(l.uid, arr);
    }
    for (const arr of m.values()) arr.sort((a, b) => b.detected_at - a.detected_at);
    return m;
  }, [limits]);

  const limitAlt = useMemo(() => {
    if (!activeLimit) return null;
    const now = Date.now() / 1000;
    return (
      accounts.find(
        (a) =>
          a.uid !== activeLimit.uid &&
          a.uid !== current &&
          a.refresh_expires_at > now &&
          // 自动推荐要避开同样被限流的账号
          !limitsByUid.has(a.uid),
      ) ?? null
    );
  }, [accounts, activeLimit, current, limitsByUid]);

  // 客户端 5.12 起可能拿不到 at-rest 密钥。此时只要 hub 有令牌副本，
  // 签到/积分/导出仍可用；切号本来就与密钥无关。
  const keyMissing = !!info && !info.at_rest_key_id;
  const vaultCount = info?.vault_tokens ?? 0;
  // 既没密钥、也没有任何副本：这些功能才真的不可用
  const tokenless = keyMissing && vaultCount === 0;

  const nowSec = Math.floor(Date.now() / 1000);
  const isExpired = (a: AccountSummary) => a.refresh_expires_at <= nowSec;
  const loggedIn = auth ? auth.logged_in : true;

  function switchBlockReason(a?: AccountSummary): string | null {
    if (!loggedIn) return '客户端未登录，请先在 WorkBuddy 客户端登录至少一个账号';
    if (a && isExpired(a)) return '凭据已过期，请先在客户端重新登录该账号';
    if (busy) return '正在执行其他操作';
    return null;
  }

  function toggleCards() {
    setCardsOpen((open) => {
      localStorage.setItem('hub.cardsOpen', open ? '0' : '1');
      return !open;
    });
  }

  /** 该账号当前仍在限流的模型：限流时间 + 恢复时间 + 剩余，用于浮层。 */
  function limitTip(uid: string): string {
    const arr = limitsByUid.get(uid) ?? [];
    if (arr.length === 0) return '';
    const now = Date.now() / 1000;
    const lines = arr.map((l) => {
      const name = l.kind === 'account' ? '账号额度' : (l.model ?? '未知模型');
      const at = l.detected_at ? `${fmtTime(l.detected_at)} 限流` : '限流中';
      const until =
        l.reset_at && l.reset_at > now
          ? `${fmtTime(l.reset_at)} 恢复（剩 ${fmtLeft(l.reset_at - now)}）`
          : '未给出恢复时间';
      return `${name} · ${at} · ${until}`;
    });
    return lines.join('\n');
  }

  /** 点通知直接切号；有任务在跑时退回确认弹窗，避免直接打断。 */
  async function quickSwitch(uid: string) {
    const blocked = switchBlockReason(accountMap.get(uid));
    if (blocked) {
      setToast({ kind: 'err', text: blocked });
      return;
    }
    if (tasks.some((t) => t.status === 'working')) {
      setAlert(null);
      await openSwitchDialog(uid);
      return;
    }
    setAlert(null);
    setQuickSwitching(labelOf(uid));
    setProgress('准备中…');
    try {
      const msg = await switchApply(uid);
      showSyncNotice(labelOf(uid));
      setToast({ kind: 'ok', text: msg });
      await new Promise((r) => setTimeout(r, 1200));
      await load();
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    } finally {
      setQuickSwitching(null);
      setProgress('');
    }
  }

  async function verifyAlert() {
    if (!alert?.signal.model) return;
    setProbing(true);
    try {
      const r = await probeModel(alert.signal.uid, alert.signal.model);
      if (r.limited) {
        setAlert({
          ...alert,
          signal: {
            ...alert.signal,
            message: r.message || alert.signal.message,
            reset_at: r.reset_at ?? alert.signal.reset_at,
          },
        });
        setToast({ kind: 'err', text: `确认限流：${r.message || '服务端返回 429'}` });
      } else if (r.http_status >= 400) {
        // 401/403/5xx 等不是「可用」：如实提示服务端返回的错误，不要误导用户。
        setToast({
          kind: 'err',
          text: `验证失败（HTTP ${r.http_status}）：${r.message || '服务端返回错误'}`,
        });
      } else {
        setToast({ kind: 'ok', text: `${r.model} 当前可用（HTTP ${r.http_status}）` });
      }
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    } finally {
      setProbing(false);
    }
  }

  async function startExport() {
    try {
      const path = await saveDialog({
        defaultPath: 'workbuddy-hub-credentials.json',
        filters: [{ name: '凭据文件', extensions: ['json'] }],
      });
      if (!path) return;
      setCredModal({ mode: 'export', path, password: '', confirm: '', busy: false });
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    }
  }

  async function startImport() {
    try {
      const picked = await openDialog({
        multiple: false,
        directory: false,
        filters: [{ name: '凭据文件', extensions: ['json'] }],
      });
      const path = Array.isArray(picked) ? picked[0] : picked;
      if (!path) return;
      setCredModal({ mode: 'import', path, password: '', confirm: '', busy: false });
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    }
  }

  async function doCheckUpdate() {
    if (updateBusy) return;
    // 已经知道有新版本时，直接打开详情
    if (updateInfo?.has_update && !updateInfo.error) {
      setUpdateOpen(true);
      return;
    }
    setUpdateBusy(true);
    try {
      const info = await checkUpdate();
      setUpdateInfo(info);
      if (info.error) {
        setToast({
          kind: 'err',
          text: `检查更新失败：${info.error}（不影响使用）`,
        });
      } else if (info.has_update) {
        setUpdateOpen(true);
      } else {
        setToast({ kind: 'ok', text: `已是最新版本 ${info.current}` });
      }
    } catch (e) {
      setToast({
        kind: 'err',
        text: `检查更新失败：${describeError(e).text}（不影响使用）`,
      });
    } finally {
      setUpdateBusy(false);
    }
  }

  async function pickClientExe() {
    try {
      const picked = await openDialog({
        multiple: false,
        directory: false,
        filters: [{ name: '客户端程序', extensions: ['exe'] }],
      });
      const path = Array.isArray(picked) ? picked[0] : picked;
      if (!path) return;
      const msg = await setClientExe(path);
      setToast({ kind: 'ok', text: msg });
      await load();
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
      await load();
    }
  }

  async function confirmDelete() {
    if (!delTarget || delBusy) return;
    setDelBusy(true);
    try {
      await deleteAccount(delTarget.uid);
      setToast({
        kind: 'ok',
        text: `已删除 ${labelOf(delTarget.uid, delTarget.short_uid)} 的本机凭据`,
      });
      setDelTarget(null);
      await load();
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    } finally {
      setDelBusy(false);
    }
  }

  async function submitCred() {
    if (!credModal || credModal.busy) return;
    const pwd = credModal.password;
    if (pwd.length < 6) {
      setToast({ kind: 'err', text: '密码至少 6 位' });
      return;
    }
    if (credModal.mode === 'export' && pwd !== credModal.confirm) {
      setToast({ kind: 'err', text: '两次输入的密码不一致' });
      return;
    }
    setCredModal({ ...credModal, busy: true });
    try {
      if (credModal.mode === 'export') {
            const n = await exportCredentials(credModal.path, pwd);
            setToast({ kind: 'ok', text: `已导出 ${n} 个账号，文件：${credModal.path}` });
      } else {
        const r = await importCredentials(credModal.path, pwd);
        setToast({
          kind: 'ok',
          text: r.vault_only
            ? `已导入 ${r.imported} 个账号的令牌副本（无客户端密钥：签到/积分可用，切号存档未变）`
            : `导入 ${r.imported} 个账号${r.skipped ? `，跳过 ${r.skipped} 个（本机已有更新的令牌）` : ''}`,
        });
        await load();
      }
      setCredModal(null);
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
      setCredModal({ ...credModal, busy: false });
    }
  }

  async function handleOpenClient() {
    try {
      await openClient();
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    }
  }

  const today = todayStr();
  const checkinStats = useMemo(() => {
    let done = 0;
    let failed = 0;
    for (const r of Object.values(checkin?.records ?? {})) {
      if (r.date !== today) continue;
      if (r.state === 'claimed' || r.state === 'already') done++;
      if (r.state === 'error') failed++;
    }
    return { done, failed, total: accounts.length };
  }, [checkin, accounts.length, today]);

  async function openSwitchDialog(uid: string) {
    const blocked = switchBlockReason(accountMap.get(uid));
    if (blocked) {
      setToast({ kind: 'err', text: blocked });
      return;
    }
    setBusy(true);
    try {
      const [sp, up] = await Promise.all([switchPlan(uid), unifyPlan(uid)]);
      setDialog({
        kind: 'switch',
        target: uid,
        targetShort: labelOf(uid, sp.target_short),
        switchPlan: sp,
        unifyPlan: up,
      });
    } catch (e) {
      setToast({ kind: 'err', text: describeError(e).text });
    } finally {
      setBusy(false);
    }
  }

  async function openUnifyDialog() {
    setBusy(true);
    try {
      const up = await unifyPlan();
      setDialog({
        kind: 'unify',
        target: current,
        targetShort: labelOf(current),
        unifyPlan: up,
      });
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    } finally {
      setBusy(false);
    }
  }

  async function confirmDialog() {
    if (!dialog) return;
    setBusy(true);
    if (dialog.kind === 'switch') setProgress('准备中…');
    try {
      if (dialog.kind === 'switch') {
        const msg = await switchApply(dialog.target);
        showSyncNotice(dialog.targetShort);
        setToast({ kind: 'ok', text: msg });
      } else {
        const r = await unifyApply(dialog.target);
        setToast({
          kind: 'ok',
          text: `已归集 ${r.updated_rows} 条任务${
            r.updated_space_rows > 0 ? `、${r.updated_space_rows} 个分组` : ''
          }到 ${dialog.targetShort}，重启客户端后生效`,
        });
      }
      setDialog(null);
      await load();
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    } finally {
      setBusy(false);
      setProgress('');
    }
  }

  async function doRollback() {
    setBusy(true);
    try {
      const n = await unifyRollback();
      setToast({ kind: 'ok', text: `已恢复 ${n} 条任务的原始归属（分组一并恢复）` });
      await load();
    } catch (e) {
      setToast({ kind: 'err', text: e instanceof Error ? e.message : String(e) });
    } finally {
      setBusy(false);
    }
  }

  const sp = dialog?.switchPlan;
  const up = dialog?.unifyPlan;
  const syncWaitLeft = syncNotice ? Math.max(0, Math.ceil((syncNotice.until - nowTick) / 1000)) : 0;
  const checkinPct = checkinStats.total
    ? Math.round((checkinStats.done / checkinStats.total) * 100)
    : 0;

  return (
    <div className="app">
      <header
        className="topbar"
        data-tauri-drag-region
        onDoubleClick={onTitlebarDoubleClick}
      >
        <div className="brand" data-tauri-drag-region>
          <img className="mark" src={appIcon} width={28} height={28} alt="" draggable={false} />
          <h1 data-tauri-drag-region>WorkBuddy Hub</h1>
          <span className="version" data-tauri-drag-region>
            v{appVersion}
          </span>
          {!isTauri && <span className="mock">示例数据</span>}
        </div>

        <div className="actions">
          <label className="search">
            <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
              <circle cx="11" cy="11" r="6.5" stroke="currentColor" strokeWidth="1.8" />
              <path d="m16 16 4 4" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
            </svg>
            <input
              ref={searchRef}
              placeholder="搜索任务、路径或账号"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            <kbd className="kbd">/</kbd>
          </label>

          <button
            className="icon-btn round"
            onClick={() => void load()}
            disabled={loading}
            title={loading ? '刷新中' : '刷新'}
            aria-label="刷新"
          >
            <svg viewBox="0 0 24 24" fill="none" className={loading ? 'spin' : ''}>
              <path
                d="M20 12a8 8 0 1 1-2.34-5.66M20 4v4h-4"
                stroke="currentColor"
                strokeWidth="1.8"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
          </button>

          <button className="btn" onClick={() => void openUnifyDialog()} disabled={busy || !current}>
            同步任务
          </button>

          <button
            className="btn"
            onClick={() => setUsageOpen(true)}
            disabled={!accounts.length}
            title="查看积分消耗与 Token 用量统计"
          >
            用量统计
          </button>

          <span className="actions-sep" />

          <button className="btn primary" onClick={() => void handleOpenClient()}>
            打开客户端
          </button>

          <button
            className={`btn update-btn ${updateInfo?.has_update ? 'accent' : ''}`}
            onClick={() => void doCheckUpdate()}
            disabled={updateBusy}
            title={
              updateInfo?.has_update
                ? `发现新版本 ${updateInfo.latest}，点击查看`
                : '检查 GitHub 上的最新版本'
            }
          >
            {updateBusy ? '检查中…' : updateInfo?.has_update ? '有新版本' : '检查更新'}
            {updateInfo?.has_update && <i className="update-dot" />}
          </button>

          <div className="theme-switch" title="主题">
            {THEMES.map((t) => (
              <button
                key={t.key}
                className={themeMode === t.key ? 'on' : ''}
                onClick={() => chooseTheme(t.key)}
                title={t.label}
                aria-label={t.label}
              >
                {t.icon}
              </button>
            ))}
          </div>

          <div className="window-controls">
            <button
              className="win-btn"
              title="最小化"
              aria-label="最小化"
              onClick={() => void winAction('min')}
            >
              <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
                <path d="M5 12h14" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
              </svg>
            </button>
            <button
              className="win-btn"
              title={maximized ? '向下还原' : '最大化'}
              aria-label={maximized ? '向下还原' : '最大化'}
              onClick={() => void winAction('max')}
            >
              <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
                {maximized ? (
                  <>
                    <rect
                      x="5.5"
                      y="8"
                      width="10.5"
                      height="10.5"
                      rx="1.6"
                      stroke="currentColor"
                      strokeWidth="1.6"
                    />
                    <path
                      d="M8.5 8V6.2c0-.66.54-1.2 1.2-1.2h8.1c.66 0 1.2.54 1.2 1.2v8.1c0 .66-.54 1.2-1.2 1.2H16"
                      stroke="currentColor"
                      strokeWidth="1.6"
                      strokeLinecap="round"
                    />
                  </>
                ) : (
                  <rect
                    x="5.5"
                    y="5.5"
                    width="13"
                    height="13"
                    rx="1.8"
                    stroke="currentColor"
                    strokeWidth="1.6"
                  />
                )}
              </svg>
            </button>
            <button
              className="win-btn close"
              title="关闭到托盘"
              aria-label="关闭"
              onClick={() => void winAction('close')}
            >
              <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
                <path
                  d="M6 6l12 12M18 6 6 18"
                  stroke="currentColor"
                  strokeWidth="1.8"
                  strokeLinecap="round"
                />
              </svg>
            </button>
          </div>
        </div>
      </header>

      <div className="body">
        <aside className="rail">
          <div className="rail-head">
            <span>账号</span>
            <span className="rail-head-right">
              <span className="rail-count">{accounts.length}</span>
              <button
                className="rail-act"
                onClick={() => void startExport()}
                disabled={tokenless}
                title={
                  tokenless
                    ? '客户端未提供密钥，且没有令牌副本，导出不可用'
                    : '导出凭据（密码加密，可拷到别的电脑导入）'
                }
              >
                导出
              </button>
              <button
                className="rail-act"
                onClick={() => void startImport()}
                title={
                  keyMissing
                    ? '没有客户端密钥：只能导入令牌副本（签到/积分可用，不会生成切号存档）'
                    : '从导出的文件导入凭据'
                }
              >
                导入
              </button>
            </span>
          </div>

          <button
            className="rail-toggle oauth-login"
            onClick={() => void startOAuthLogin()}
            disabled={!!oauthLogin || busy}
            title="在浏览器里登录新账号；不退出当前账号，也不会注销其它账号的登录"
          >
            ＋ 登录新账号（无需退出当前）
          </button>

          {!loggedIn && (
            <div className="rail-banner" role="status">
              <p>客户端未登录，请先在 WorkBuddy 客户端登录至少一个账号</p>
              <button className="btn sm primary" onClick={() => void handleOpenClient()}>
                打开客户端
              </button>
            </div>
          )}

          <div className="rail-list">
            {accounts.length === 0 && (
              <div className="rail-empty">
                <p>还没有账号存档</p>
                <span>登录客户端后会自动导入当前账号</span>
                <button className="btn sm" onClick={() => void handleOpenClient()}>
                  打开客户端
                </button>
              </div>
            )}
            {[...accountMap.values()]
              .sort((a, b) => b.taskCount - a.taskCount)
              .map((a) => {
                const ck = checkin?.records?.[a.uid];
                const fresh = ck && ck.date === today;
                const expiredAcct = isExpired(a);
                const cr = credits?.credits?.[a.uid];
                // valid=false 有两种：真被吊销，或仅 access token 过期而 refresh token 仍有效。
                // 后者切回时客户端能自动续期，不能当成「登录失效」禁掉切换。
                const invalidToken = cr?.valid === false;
                const accessExpired = invalidToken && cr?.access_expired === true;
                const tokenRevoked = invalidToken && !accessExpired;
                const acctLimits = limitsByUid.get(a.uid) ?? [];
                const limited = acctLimits.length > 0;
                const blocked = tokenRevoked
                  ? '登录态已失效，请先在客户端登录一次该账号'
                  : switchBlockReason(a);
                return (
                  <div
                    key={a.uid}
                    className={`account ${a.isCurrent ? 'current' : ''} ${
                      a.taskCount === 0 ? 'empty' : ''
                    } ${expiredAcct || tokenRevoked ? 'expired' : ''} ${
                      limited ? 'limited' : ''
                    }`}
                    title={`${labelOf(a.uid, a.short_uid)}${
                      profiles?.profiles?.[a.uid]?.nickname
                        ? `（${profiles.profiles[a.uid].nickname}）`
                        : ''
                    }\n${a.uid}\n凭据到期 ${fmtDate(a.refresh_expires_at)}${
                      fresh ? `\n签到：${ck.message}` : ''
                    }`}
                  >
                    <span className="avatar" style={avatarStyle(a.uid)}>
                      {a.short_uid.slice(0, 2).toUpperCase()}
                    </span>
                    <div className="account-info">
                      <div className="account-top">
                        <span className="acct-label">{labelOf(a.uid, a.short_uid)}</span>
                        {a.taskCount > 0 && <span className="badge">{a.taskCount}</span>}
                      </div>
                      <div className="account-sub">
                        {accessExpired ? (
                          <span
                            className="expired-text"
                            title="访问令牌已过期，刷新令牌仍有效；切回该账号时客户端会自动续期"
                          >
                            访问令牌过期
                          </span>
                        ) : invalidToken ? (
                          <span className="expired-text" title="服务端已不认这个账号的令牌">
                            登录失效
                          </span>
                        ) : limited ? (
                          <span
                            className={`limit-tag ${
                              acctLimits.some((l) => l.kind === 'account') ? 'account' : ''
                            }`}
                            onMouseEnter={(e) => {
                              const r = e.currentTarget.getBoundingClientRect();
                              setHoverTip({
                                text: limitTip(a.uid),
                                left: Math.min(r.left, window.innerWidth - 300),
                                top: r.bottom + 8,
                              });
                            }}
                            onMouseLeave={() => setHoverTip(null)}
                          >
                            限流
                          </span>
                        ) : expiredAcct ? (
                          <span
                            className="expired-text"
                            title={`凭据到期 ${fmtDate(a.refresh_expires_at)}`}
                          >
                            凭据已过期
                          </span>
                        ) : fresh ? (
                          <span
                            className={`checkin-tick ${
                              ck.state === 'error' ? 'bad' : ck.state === 'inactive' ? 'off' : ''
                            }`}
                            title={ck.message}
                          >
                            {ck.state === 'error'
                              ? '签到失败'
                              : ck.state === 'inactive'
                                ? '无活动'
                                : `已签 ${ck.streak_days} 天`}
                          </span>
                        ) : (
                          <span>{fmtDate(a.refresh_expires_at)} 到期</span>
                        )}
                        {cr && !invalidToken && (
                          <>
                            <span className="sep">·</span>
                            <span
                              className={`credits ${cr.remaining < 100 ? 'low' : ''}`}
                              title={`剩余积分（总额 ${fmtInt(cr.total)}）`}
                            >
                              {fmtCredit(cr.remaining)} 积分
                            </span>
                          </>
                        )}
                      </div>
                    </div>
                    <span className="row-actions">
                      {a.isCurrent ? (
                        <span className="current-tag">当前</span>
                      ) : (
                        <span
                          className="switch-wrap"
                          onMouseEnter={(e) => {
                            const text = [blocked, limitTip(a.uid)].filter(Boolean).join('\n');
                            if (!text) return;
                            const r = e.currentTarget.getBoundingClientRect();
                            setHoverTip({
                              text,
                              // 放在按钮右侧，避免盖住账号行导致看不清
                              left: Math.min(r.right + 10, window.innerWidth - 260),
                              top: r.top,
                            });
                          }}
                          onMouseLeave={() => setHoverTip(null)}
                        >
                          <button
                            className="mini"
                            disabled={blocked !== null}
                            onClick={() => void openSwitchDialog(a.uid)}
                          >
                            切换
                          </button>
                        </span>
                      )}
                      {!a.isCurrent && (
                        <button
                          className="mini danger"
                          title="删除本机凭据存档（不影响客户端登录和任务记录）"
                          onClick={() => setDelTarget(a)}
                        >
                          删除
                        </button>
                      )}
                    </span>
                  </div>
                );
              })}
          </div>

          {cardsOpen && (
            <div className="rail-foot">
            <section className="side-card checkin-card">
              <div className="side-card-head">
                <span className="side-card-title">每日签到</span>
                <span className="side-card-meta">
                  {checkinStats.done}/{checkinStats.total || accounts.length}
                </span>
              </div>
              <div className="checkin-bar">
                <i style={{ width: `${checkinPct}%` }} />
              </div>
              <p className="checkin-note">
                {tokenless
                  ? '客户端未提供密钥，且没有令牌副本：签到与积分已停用'
                  : checkinBusy
                    ? checkinStep || '正在签到…'
                    : checkin?.last_summary || '还没有签到记录'}
              </p>
              <div className="checkin-actions">
                <button
                  className="btn sm primary"
                  onClick={() => void doCheckin()}
                  disabled={checkinBusy || accounts.length === 0 || tokenless}
                  title={
                    tokenless
                      ? '客户端未提供密钥，且没有令牌副本，签到不可用'
                      : undefined
                  }
                >
                  {checkinBusy ? '签到中…' : '立即签到'}
                </button>
                <button
                  className={`toggle ${checkin?.auto ? 'on' : ''}`}
                  onClick={() => void toggleAutoCheckin(!checkin?.auto)}
                  aria-pressed={!!checkin?.auto}
                  disabled={tokenless}
                  title={
                    tokenless
                      ? '客户端未提供密钥，且没有令牌副本，自动签到不可用'
                      : checkin?.auto
                        ? '自动签到已开启'
                        : '自动签到已关闭'
                  }
                >
                  <i />
                </button>
                <span className="checkin-auto-label">自动</span>
              </div>
            </section>

            {ownership?.unified_to && (
              <section className="side-card unified">
                <div className="side-card-head">
                  <span className="side-card-title">任务归集</span>
                  <span className="pill current-pill">已归集</span>
                </div>
                <p>
                  目标 {ownership.unified_to.slice(0, 8)} · {Object.keys(ownership.sessions).length}{' '}
                  条记录
                  {ownership.spaces && Object.keys(ownership.spaces).length > 0
                    ? ` · ${Object.keys(ownership.spaces).length} 个分组`
                    : ''}
                </p>
                <button className="mini wide" disabled={busy} onClick={() => void doRollback()}>
                  恢复原始归属
                </button>
              </section>
            )}

            {info && (
              <section className="side-card probe">
                <div className="probe-row">
                  <span>客户端</span>
                  <span className="probe-exe">
                    <code title={info.exe ?? ''}>
                      {info.exe ? shortPath(info.exe) : '未找到'}
                    </code>
                    <button
                      className="mini"
                      title="自动探测不到时，手动指定客户端主程序（不是激活器）"
                      onClick={() => void pickClientExe()}
                    >
                      更改
                    </button>
                  </span>
                </div>
                <div className="probe-row">
                  <span>数据库</span>
                  <code>{info.db_ok ? '可读' : '不可读'}</code>
                </div>
                <div className="probe-row">
                  <span>密钥</span>
                  <code title={info.at_rest_key_id ? undefined : '客户端未提供 at-rest 密钥'}>
                    {info.at_rest_key_id ?? '不可用'}
                  </code>
                </div>
                {keyMissing && (
                  <p className="probe-note">
                    {vaultCount > 0 ? (
                      <>
                        客户端未提供密钥，暂用 hub 令牌副本（{vaultCount} 个账号）：
                        签到、积分、导出仍可用；<b>切号不受影响</b>。
                        新登录的账号会自动存档，但签到/积分要等能读到密钥后才会补入令牌副本。
                      </>
                    ) : (
                      <>
                        客户端未提供密钥（5.12 起常见）：签到、积分、导出已停用；
                        <b>切号不受影响</b>，令牌按原样搬运。
                      </>
                    )}
                  </p>
                )}
                <div className="probe-row">
                  <span>开机自启</span>
                  <button
                    className={`toggle sm ${autostart ? 'on' : ''}`}
                    onClick={() => void toggleAutostart(!autostart)}
                    aria-pressed={autostart}
                  >
                    <i />
                  </button>
                </div>
              </section>
            )}
            </div>
          )}

          <button className="rail-toggle" onClick={toggleCards} aria-expanded={cardsOpen}>
            <span>{cardsOpen ? '收起面板' : '展开面板'}</span>
            <svg viewBox="0 0 24 24" fill="none" aria-hidden="true">
              <path
                d={cardsOpen ? 'M6 14l6-6 6 6' : 'M6 10l6 6 6-6'}
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
          </button>
        </aside>

        <main className="main">
          <div className="subbar">
            <div className="filters">
              {['all', ...Object.keys(statusCounts)].map((s) => (
                <button
                  key={s}
                  className={`chip ${statusFilter === s ? 'on' : ''}`}
                  onClick={() => setStatusFilter(s)}
                >
                  {s === 'all' ? '全部' : STATUS_LABEL[s] ?? s}
                  <span className="chip-n">{s === 'all' ? tasks.length : statusCounts[s]}</span>
                </button>
              ))}
            </div>

            <div className="subbar-right">
              <span
                className={`conn ${
                  !loggedIn ? 'bad' : info ? (info.exe ? 'ok' : 'bad') : ''
                }`}
              >
                <i />
                {!loggedIn
                  ? '客户端未登录'
                  : info
                    ? info.exe
                      ? '客户端已连接'
                      : '未找到客户端'
                    : '正在检测'}
                <em>·</em>
                {accounts.length} 个账号
              </span>
              <div className="seg">
                <button
                  className={groupBy === 'account' ? 'on' : ''}
                  title="按原始归属账号分组（任务归集后仍保留）"
                  onClick={() => setGroupBy('account')}
                >
                  按账号
                </button>
                <button
                  className={groupBy === 'time' ? 'on' : ''}
                  onClick={() => setGroupBy('time')}
                >
                  按时间
                </button>
              </div>
            </div>
          </div>

          <div className="stream">
            {error && <div className="error">读取失败：{error}</div>}

            {syncNotice && (
              <div className="sync-wait-banner" role="status">
                <span className="sync-wait-icon" aria-hidden="true">
                  <svg
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    strokeWidth="1.8"
                    strokeLinecap="round"
                    strokeLinejoin="round"
                  >
                    <circle cx="12" cy="12" r="8.5" />
                    <path d="M12 7.5v5l3.2 1.9" />
                  </svg>
                </span>
                <div className="sync-wait-copy">
                  <strong>
                    已切换到 {syncNotice.target} · 正在等待任务与上下文同步
                    {syncWaitLeft > 0 ? `（约 ${syncWaitLeft} 秒）` : ''}
                  </strong>
                  <p>
                    hub 重启 WorkBuddy 后需要约 {SYNC_WAIT_SECONDS} 秒完成同步，请耐心等待；
                    这段时间任务列表和上下文可能还没更新，不要重复切换或关闭客户端。
                  </p>
                </div>
                <button
                  className="mini sync-wait-close"
                  onClick={() => setSyncNotice(null)}
                  title="提前关闭等待提示"
                >
                  知道了
                </button>
              </div>
            )}

            {activeLimit && !limitMuted && (
              <div className="limit-banner">
                <div className="limit-main">
                  <div className="limit-title">
                    <b>检测到限流</b>
                    <span>
                      账号 <code>{labelOf(activeLimit.uid)}</code> ·{' '}
                      {activeLimit.kind === 'account' ? '账号额度' : '单模型'}
                      {activeLimit.model ? ` · ${activeLimit.model}` : ''} ·{' '}
                      {activeLimit.reset_at
                        ? activeLimit.reset_at > Date.now() / 1000
                          ? `冷却至 ${fmtTime(activeLimit.reset_at)}`
                          : '已过重置时间，可继续使用'
                        : '按退避冷却'}
                    </span>
                  </div>
                  <code className="limit-msg">{activeLimit.message}</code>
                </div>
                <div className="limit-actions">
                  {limitAlt && (
                    <button
                      className="btn primary"
                      disabled={switchBlockReason(limitAlt) !== null}
                      title={switchBlockReason(limitAlt) ?? undefined}
                      onClick={() => void openSwitchDialog(limitAlt.uid)}
                    >
                      换到 {labelOf(limitAlt.uid, limitAlt.short_uid)}
                    </button>
                  )}
                  <button className="btn" onClick={() => setLimitMuted(true)}>
                    忽略
                  </button>
                </div>
              </div>
            )}

            {!error && filtered.length === 0 && !loading && (
              <div className="empty-state">
                {!loggedIn ? (
                  <>
                    <p>客户端未登录</p>
                    <span>先在 WorkBuddy 客户端登录一个账号，再回来看任务</span>
                  </>
                ) : tasks.length === 0 ? (
                  <>
                    <p>还没有任务</p>
                    <span>在 WorkBuddy 里新建一个会话，这里就会出现</span>
                  </>
                ) : (
                  <>
                    <p>没有匹配的任务</p>
                    <span>试试清空搜索或换个筛选条件</span>
                  </>
                )}
              </div>
            )}

            {grouped.map((g) => {
              const acc = accountMap.get(g.key);
              const label =
                groupBy === 'account' ? labelOf(g.key, acc?.short_uid) : g.key;
              return (
                <section className="group" key={g.key}>
                  <div className="group-head">
                    {groupBy === 'account' && (
                      <span className="avatar xs" style={avatarStyle(g.key)}>
                        {g.key.slice(0, 2).toUpperCase()}
                      </span>
                    )}
                    <h2>{label}</h2>
                    {groupBy === 'account' && acc?.isCurrent && (
                      <span className="pill current-pill">当前登录</span>
                    )}
                    <span className="group-n">{g.rows.length} 个任务</span>
                  </div>
                  <div className="cards">
                    {g.rows.map((t) => (
                      <article
                        className="card"
                        key={t.id}
                        data-status={t.status}
                        onClick={() => setDetail(t)}
                        title={`${t.cwd}\n点击查看对话`}
                      >
                        <div className="card-top">
                          <h3>{t.title}</h3>
                          <span className={`status ${t.status}`}>
                            <i />
                            {STATUS_LABEL[t.status] ?? t.status}
                          </span>
                        </div>
                        <div className="card-meta">
                          <code>{labelOf(ownerUidOf(ownership, t))}</code>
                          <span className="sep">·</span>
                          <span>{fmtTime(t.updated_at)}</span>
                          <span className="sep">·</span>
                          <span className="path">{shortPath(t.cwd)}</span>
                        </div>
                      </article>
                    ))}
                  </div>
                </section>
              );
            })}
          </div>
        </main>
      </div>

      {detail && (
        <TaskDetail
          task={detail}
          accountLabel={labelOf(ownerUidOf(ownership, detail))}
          onClose={() => setDetail(null)}
          onOpenFolder={(p) => void openFolder(p)}
        />
      )}

      {hoverTip && (
        <div className="hover-tip" style={{ left: hoverTip.left, top: hoverTip.top }}>
          {hoverTip.text.split('\n').map((line, i) => (
            <div key={i}>{line}</div>
          ))}
        </div>
      )}

      {alert && (
        <div className="limit-toast" role="alert">
          <div className="limit-toast-head">
            <b>账号被限流</b>
            <button className="mini" onClick={() => setAlert(null)} title="关闭">
              ×
            </button>
          </div>
          <p className="limit-toast-body">
            <code>{labelOf(alert.signal.uid)}</code>
            <span className="sep">·</span>
            {alert.signal.kind === 'account'
              ? '账号额度'
              : (alert.signal.model ?? '未知模型')}
            {alert.signal.reset_at ? (
              <>
                <span className="sep">·</span>
                {fmtTime(alert.signal.reset_at)} 恢复
              </>
            ) : null}
          </p>
          <div className="limit-toast-actions">
            {alert.next_uid && (
              <button
                className="btn primary sm"
                onClick={() => void quickSwitch(alert.next_uid!)}
              >
                切换到 {labelOf(alert.next_uid)}
              </button>
            )}
            {alert.signal.model && (
              <button className="btn sm" disabled={probing} onClick={() => void verifyAlert()}>
                {probing ? '检测中…' : '验证'}
              </button>
            )}
            <button className="btn sm" onClick={() => setAlert(null)}>
              忽略
            </button>
          </div>
        </div>
      )}

      {quickSwitching && (
        <div className="modal-backdrop">
          <div className="modal">
            <div className="modal-body">
              <div className="switching">
                <div className="switch-spinner" />
                <p className="switch-step">{progress || '正在切换…'}</p>
                <p className="switch-hint">
                  正在切换到 {quickSwitching}，客户端会关闭并重新打开。
                </p>
              </div>
              <SyncWaitNotice compact />
            </div>
          </div>
        </div>
      )}

      {updateOpen && updateInfo && (
        <div className="modal-backdrop" onClick={() => setUpdateOpen(false)}>
          <div className="modal update-modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h2>发现新版本 {updateInfo.latest}</h2>
              <p>
                当前 {updateInfo.current}
                {updateInfo.published_at
                  ? ` · 发布于 ${updateInfo.published_at.slice(0, 10)}`
                  : ''}
              </p>
            </div>
            <div className="modal-body">
              {updateInfo.notes ? (
                <pre className="update-notes">{updateInfo.notes}</pre>
              ) : (
                <p className="cred-hint">
                  这个版本没有填写更新说明，可以直接去发布页查看。
                </p>
              )}
            </div>
            <div className="modal-foot">
              <button className="btn sm" onClick={() => setUpdateOpen(false)}>
                稍后
              </button>
              <button
                className="btn primary sm"
                onClick={() => {
                  void openUrl(updateInfo.url);
                  setUpdateOpen(false);
                }}
              >
                打开发布页
              </button>
            </div>
          </div>
        </div>
      )}

      {delTarget && (
        <div
          className="modal-backdrop"
          onClick={() => !delBusy && setDelTarget(null)}
        >
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h2>删除账号</h2>
              <p>{labelOf(delTarget.uid, delTarget.short_uid)}</p>
            </div>
            <div className="modal-body">
              <p className="cred-hint">
                只删除本机保存的凭据存档。客户端里的登录态、任务记录都不受影响；
                以后再登录该账号，hub 会重新存档。
              </p>
            </div>
            <div className="modal-foot">
              <button className="btn sm" disabled={delBusy} onClick={() => setDelTarget(null)}>
                取消
              </button>
              <button
                className="btn danger sm"
                disabled={delBusy}
                onClick={() => void confirmDelete()}
              >
                {delBusy ? '删除中…' : '删除'}
              </button>
            </div>
          </div>
        </div>
      )}

      {credModal && (
        <div
          className="modal-backdrop"
          onClick={() => !credModal.busy && setCredModal(null)}
        >
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h2>{credModal.mode === 'export' ? '导出凭据' : '导入凭据'}</h2>
              <p>{credModal.path}</p>
            </div>
            <div className="modal-body">
              <p className="cred-hint">
                {credModal.mode === 'export'
                  ? '文件用这个密码加密（PBKDF2-HMAC-SHA256 600,000 次 + AES-256-GCM）。换电脑导入时要输入同一个密码，密码丢失无法恢复。'
                  : '输入导出时设置的密码。只导入本机没有、或更新的账号令牌。'}
              </p>
              <input
                className="field-input"
                type="password"
                placeholder="密码（至少 6 位）"
                autoFocus
                value={credModal.password}
                onChange={(e) =>
                  setCredModal({ ...credModal, password: e.target.value })
                }
              />
              {credModal.mode === 'export' && (
                <input
                  className="field-input"
                  type="password"
                  placeholder="再输一次"
                  value={credModal.confirm}
                  onChange={(e) =>
                    setCredModal({ ...credModal, confirm: e.target.value })
                  }
                />
              )}
            </div>
            <div className="modal-foot">
              <button
                className="btn sm"
                disabled={credModal.busy}
                onClick={() => setCredModal(null)}
              >
                取消
              </button>
              <button
                className="btn primary sm"
                disabled={credModal.busy}
                onClick={() => void submitCred()}
              >
                {credModal.busy
                  ? '处理中…'
                  : credModal.mode === 'export'
                    ? '导出'
                    : '导入'}
              </button>
            </div>
          </div>
        </div>
      )}

      {dialog && (
        <div className="modal-backdrop" onClick={() => !busy && setDialog(null)}>
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h2>{dialog.kind === 'switch' ? '切换账号' : '同步任务到当前账号'}</h2>
              <p>
                {dialog.kind === 'switch'
                  ? `${sp ? labelOf(sp.current_uid, sp.current_short) : '—'} → ${dialog.targetShort}`
                  : `目标 ${dialog.targetShort}`}
              </p>
            </div>

            <div className="modal-body">
              {busy && dialog.kind === 'switch' ? (
                <>
                  <div className="switching">
                    <div className="switch-spinner" />
                    <p className="switch-step">{progress || '正在切换…'}</p>
                    <p className="switch-hint">客户端会关闭并重新打开，过程中请勿关闭本窗口。</p>
                  </div>
                  <SyncWaitNotice compact />
                </>
              ) : (
                <>
                  {dialog.kind === 'switch' && <SyncWaitNotice />}
                  {dialog.kind === 'switch' && sp && (
                    <>
                      <div className="kv">
                        <span>目标任务</span>
                        <b>{sp.target_task_count} 个</b>
                      </div>
                      <div className="kv">
                        <span>中断任务</span>
                        <b className={sp.working_tasks.length > 0 ? 'warn-text' : ''}>
                          {sp.working_tasks.length} 个
                        </b>
                      </div>
                    </>
                  )}

                  {up && (
                    <>
                      <div className="kv">
                        <span>归集任务</span>
                        <b>{up.to_update} 条</b>
                      </div>
                      <div className="kv">
                        <span>已在名下</span>
                        <b>{up.already_target} 条</b>
                      </div>
                      {up.total_spaces > 0 && (
                        <div className="kv">
                          <span>归集分组</span>
                          <b>{up.spaces_to_update} 个</b>
                        </div>
                      )}
                    </>
                  )}

                  {up && up.by_account.length > 0 && (
                    <div className="dist">
                      <span className="dist-label">原始归属</span>
                      <div className="dist-rows">
                        {up.by_account.map(([uid, n]) => (
                          <span key={uid} className="dist-item">
                            <code>{labelOf(uid)}</code>
                            <b>{n}</b>
                          </span>
                        ))}
                      </div>
                    </div>
                  )}

                  {dialog.kind === 'switch' && sp && sp.working_tasks.length > 0 && (
                    <div className="modal-warn">
                      <p>以下任务正在运行，切换会中断它们：</p>
                      <ul>
                        {sp.working_tasks.map(([uid, title], i) => (
                          <li key={i}>
                            <code>{uid}</code> {title}
                          </li>
                        ))}
                      </ul>
                    </div>
                  )}

                  <div className="modal-note">
                    {dialog.kind === 'switch'
                      ? `操作会退出并重启 WorkBuddy 客户端；重启后需等待约 ${SYNC_WAIT_SECONDS} 秒同步任务和上下文。凭据与数据库都会先备份。`
                      : '操作只改数据库中的任务与分组归属，不会重启客户端；重启后生效。写库前会自动快照。'}
                  </div>
                </>
              )}
            </div>

            <div className="modal-foot">
              <button className="btn" onClick={() => setDialog(null)} disabled={busy}>
                取消
              </button>
              <button className="btn primary" onClick={() => void confirmDialog()} disabled={busy}>
                {busy ? progress || '执行中…' : dialog.kind === 'switch' ? '确认切换' : '确认同步'}
              </button>
            </div>
          </div>
        </div>
      )}

      {usageOpen && (
        <UsagePanel
          accounts={accounts}
          labelOf={labelOf}
          onClose={() => setUsageOpen(false)}
        />
      )}

      {oauthLogin && (
        <div className="modal-backdrop">
          <div className="modal oauth-modal">
            <div className="modal-head">
              <h2>登录新账号</h2>
              <p>无需退出当前 WorkBuddy，也不会注销其它账号</p>
            </div>
            <div className="modal-body">
              {oauthLogin.error ? (
                <p className="oauth-error">{oauthLogin.error}</p>
              ) : (
                <div className="switching">
                  <div className="switch-spinner" />
                  <p className="switch-step">
                    {oauthLogin.busy ? '正在打开浏览器…' : '等待在浏览器中完成登录…'}
                  </p>
                  <p className="switch-hint">
                    已打开 WorkBuddy 官方授权页。扫码或登录完成后，新账号会自动加入列表；当前账号的登录态保持不变。
                  </p>
                </div>
              )}
            </div>
            <div className="modal-foot">
              {oauthLogin.error ? (
                <>
                  <button className="btn" onClick={() => void cancelOAuthLogin()}>
                    关闭
                  </button>
                  <button
                    className="btn primary"
                    onClick={() => {
                      void cancelOAuthLogin();
                      void startOAuthLogin();
                    }}
                  >
                    重新登录
                  </button>
                </>
              ) : (
                <>
                  <button className="btn" onClick={() => void cancelOAuthLogin()}>
                    取消
                  </button>
                  <button
                    className="btn primary"
                    onClick={() => void reopenOAuthPage()}
                    disabled={oauthLogin.busy}
                  >
                    重新打开授权页
                  </button>
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {toast && <div className={`toast ${toast.kind}`}>{toast.text}</div>}
    </div>
  );
}
