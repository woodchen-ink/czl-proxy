import { formatBytes, formatCount, formatMs, formatPct } from "@/lib/format"
import type { LatencyQuantiles, NodeOverviewRow, NodeProcess } from "../node-types"

export function Stat({ label, value, hint }: { label: string; value: string; hint?: string }) {
  return (
    <div>
      <div className="text-sm text-foreground-muted">{label}</div>
      <div className="mt-0.5 text-lg font-semibold tabular-nums">{value}</div>
      {hint && <div className="text-xs text-foreground-subtle">{hint}</div>}
    </div>
  )
}

function LatencyStat({ label, q }: { label: string; q: LatencyQuantiles | undefined }) {
  if (!q || q.count === 0) return <Stat label={label} value="-" hint="暂无样本" />
  return <Stat label={label} value={`${formatMs(q.p50_ms)} / ${formatMs(q.p99_ms)}`} hint={`P95 ${formatMs(q.p95_ms)} · ${formatCount(q.count)} 个样本`} />
}

const UPGRADE_HINT = "升级节点后可见"

function busyHint(p: NodeProcess): string {
  if (p.busy_fraction === null) return UPGRADE_HINT
  if (p.window_sec <= 0) return "刚启动, 采样中"
  return `${p.num_workers} 个 worker · 队列 ${formatCount(p.global_queue_depth)}`
}

function fdHint(p: NodeProcess): string {
  if (p.busy_fraction === null) return UPGRADE_HINT
  return p.max_fds > 0 ? `上限 ${formatCount(p.max_fds)} (${formatPct(p.open_fds / p.max_fds)})` : "上限不限"
}

// ProcessStats 进程指标: CPU 与 tokio 繁忙度是近 1 分钟窗口, 其余是瞬时值; 读不到 (非 Linux / 旧版节点) 显示 "-"
function ProcessStats({ p }: { p: NodeProcess }) {
  const sampled = p.window_sec > 0
  return (
    <div className="grid grid-cols-2 gap-x-6 gap-y-4 sm:grid-cols-3">
      <Stat
        label="CPU"
        value={sampled && p.num_cpu > 0 ? formatPct(p.cpu_cores / p.num_cpu) : "-"}
        hint={sampled ? `${p.cpu_cores.toFixed(2)} 核 / 共 ${p.num_cpu} 核` : "刚启动, 采样中"}
      />
      <Stat
        label="运行时繁忙度"
        value={sampled && p.busy_fraction !== null ? formatPct(p.busy_fraction) : "-"}
        hint={busyHint(p)}
      />
      <Stat label="内存" value={p.rss_bytes > 0 ? formatBytes(p.rss_bytes) : "-"} hint="进程常驻内存 (RSS)" />
      <Stat label="异步任务" value={formatCount(p.tasks)} hint="tokio 存活任务数" />
      <Stat
        label="线程"
        value={p.threads > 0 ? formatCount(p.threads) : "-"}
        hint={p.busy_fraction === null ? UPGRADE_HINT : "worker + blocking 线程池"}
      />
      <Stat label="文件句柄" value={p.open_fds > 0 ? formatCount(p.open_fds) : "-"} hint={fdHint(p)} />
    </div>
  )
}

// NodeProcessSection 节点自身开销: 进程指标 (见 ProcessStats) 与小响应延迟分位数 (近 5 分钟)。
// 繁忙度接近 100% 而 CPU 不高, 多半是请求路径上有阻塞调用; 命中延迟不含回源, 反映节点处理耗时
export default function NodeProcessSection({ live }: { live: NodeOverviewRow["live"] }) {
  const p = live?.process
  const l = live?.latency
  const empty = !live ? "节点离线, 没有实时数据" : !p && !l ? "该节点的程序版本还不上报这些指标, 升级后可见" : ""

  return (
    <section className="space-y-3 border-t pt-4">
      <h3 className="text-sm font-semibold">
        进程与延迟 <span className="font-normal text-foreground-subtle">CPU / 繁忙度近 1 分钟, 延迟近 5 分钟 &lt;256KB 的响应</span>
      </h3>
      {empty ? (
        <p className="text-sm text-foreground-muted">{empty}</p>
      ) : (
        <div className="space-y-4">
          {p && <ProcessStats p={p} />}
          {l && (
            <div className="grid grid-cols-2 gap-x-6 gap-y-4 sm:grid-cols-3">
              <LatencyStat label="命中延迟 P50 / P99" q={l.hit} />
              <LatencyStat label="回源延迟 P50 / P99" q={l.origin} />
            </div>
          )}
        </div>
      )}
    </section>
  )
}
