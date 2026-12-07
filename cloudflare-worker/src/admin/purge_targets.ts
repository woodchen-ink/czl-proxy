/**
 * 后台发起的 CDN 清理: 目标按访问域名补全后分域名执行
 *
 * 后台跑在中控域名上, 访客走的是节点域名 (「DNS」页登记的访问域名), 所以站内路径只能在这里补全。
 */
import { hubStub, type Env } from '../env';
import { HttpError } from '../lib/http';
import type { DnsDomain } from '../hub/dns_domains';
import { purge, type PurgeRequest, type PurgeResult } from './cdn';
import type { CDNProvider } from './config';

async function accessDomains(env: Env): Promise<string[]> {
	const domains = (await hubStub(env).dnsOp('listDomains', {})) as DnsDomain[];
	if (domains.length === 0) throw new HttpError(400, '还没有登记访问域名, 请先在「DNS」页添加, 或填写完整网址');
	return domains.map((d) => d.hostname);
}

// resolveTargets 以 / 开头的 URL / 前缀按每个访问域名各展开一份; 主机清理不填目标时取全部访问域名
export async function resolveTargets(env: Env, req: PurgeRequest): Promise<PurgeRequest> {
	const targets = (req.targets ?? []).map((t) => String(t).trim()).filter(Boolean);
	if (req.type === 'hosts') {
		return { type: req.type, targets: targets.length ? targets : await accessDomains(env) };
	}
	if ((req.type !== 'urls' && req.type !== 'prefixes') || !targets.some((t) => t.startsWith('/'))) {
		return { type: req.type, targets };
	}
	const domains = await accessDomains(env);
	return { type: req.type, targets: targets.flatMap((t) => (t.startsWith('/') ? domains.map((h) => `https://${h}${t}`) : [t])) };
}

function hostOf(target: string): string {
	return target.replace(/^https?:\/\//i, '').split('/')[0].toLowerCase();
}

/**
 * 按域名分批调用厂商接口: 一批里只要有一个域名不属于该 CDN 站点就会整批被拒, 分开后不互相牵连。
 * `targets` 返回清理成功的目标; 有任一域名失败则 `success=false`, message 带上是哪个。
 */
export async function purgeByHost(provider: CDNProvider, req: PurgeRequest): Promise<PurgeResult & { targets: string[] }> {
	const targets = req.targets ?? [];
	if (req.type === 'all' || req.type === 'tags' || targets.length === 0) {
		return { ...(await purge(provider, req)), targets };
	}
	const groups = new Map<string, string[]>();
	for (const t of targets) groups.set(hostOf(t), [...(groups.get(hostOf(t)) ?? []), t]);

	const done = await Promise.all(
		[...groups].map(async ([host, list]) => ({ host, list, res: await purge(provider, { type: req.type, targets: list }) })),
	);
	const failed = done.filter((d) => !d.res.success);
	return {
		provider_id: provider.ID,
		provider: provider.Type,
		success: failed.length === 0,
		job_id: done.map((d) => d.res.job_id).filter(Boolean).join(', ') || undefined,
		message: failed.length ? failed.map((d) => `${d.host}: ${d.res.message ?? '清理失败'}`).join('; ') : undefined,
		raw: done.map((d) => d.res.raw ?? d.res.message),
		targets: done.filter((d) => d.res.success).flatMap((d) => d.list),
	};
}
