import { assert, assertEquals, assertRejects } from '@std/assert';
import { BifrostError, Rpc } from '@deltarocks/bifrostlink';
import { type Address, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import {
	connectHost,
	type HostLink,
	keepShareMapped,
	serveKeepalive,
	type ShareResult,
} from './session.ts';
import { sleep, within } from './testing.ts';

type Answer<T> = { kind: 'ok'; value: T } | { kind: 'err'; error: unknown };

function settled<T>(promise: Promise<T>): Promise<Answer<T>> {
	return promise.then(
		(value) => ({ kind: 'ok', value }),
		(error) => ({ kind: 'err', error }),
	);
}

function answered(value: unknown): string {
	return JSON.stringify(
		value,
		(_key, v) =>
			v instanceof Error
				? `${v.name}: ${v.message}`
				: typeof v === 'bigint'
				? v.toString()
				: v,
	) ?? String(value);
}

const SCRIPT = Deno.env.get('SBX_WIN_VM');
const DIR = Deno.env.get('SBX_WIN_VM_DIR');
const SERIAL = Deno.env.get('SBX_WIN_VM_SERIAL');
const AGENT_EXE = Deno.env.get('REMOWT_WINDOWS_AGENT');
const RELAY_EXE = Deno.env.get('REMOWT_WINDOWS_RELAY');
const AGENT = 'C:\\sbx\\remowt-agent.exe';
const RELAY = 'C:\\Windows\\Temp\\pipe_relay.exe';
const PIPE = 'remowt-test';
const STEP = 60_000;
const HOST_SILENCE_MS = 15_000;
const CLEAN_UP =
	"Get-CimInstance Win32_Process | Where-Object { ($_.ExecutablePath -eq 'C:\\sbx\\remowt-agent.exe') -or ($_.Name -eq 'PING.EXE' -and $_.CommandLine -match '-n 60[0-9] ') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";

function encoded(script: string): string {
	const utf16 = new Uint8Array(script.length * 2);
	for (let i = 0; i < script.length; i++) {
		const code = script.charCodeAt(i);
		utf16[i * 2] = code & 0xff;
		utf16[i * 2 + 1] = code >> 8;
	}
	let binary = '';
	for (const byte of utf16) {
		binary += String.fromCharCode(byte);
	}
	return `powershell -NoProfile -EncodedCommand ${btoa(binary)}`;
}

async function vm(args: string[]): Promise<Deno.CommandOutput> {
	return await within(
		new Deno.Command(SCRIPT!, {
			args: [DIR!, ...args],
			stdin: 'null',
			stdout: 'piped',
			stderr: 'piped',
		}).output(),
		STEP,
	);
}

async function run(powershell: string): Promise<string> {
	return new TextDecoder().decode(
		(await vm(['ssh', encoded(powershell)])).stdout,
	);
}

async function prepare() {
	await run(CLEAN_UP);
	for (
		const [exe, dir] of [[AGENT_EXE, 'C:/sbx/'], [
			RELAY_EXE,
			'C:/Windows/Temp/',
		]]
	) {
		if (exe !== undefined) {
			const copied = await vm(['scp-to', dir!, exe]);
			assert(copied.success, `copying ${exe}`);
		}
	}
}

async function startInBackground(args: string, log: string) {
	const started = await run(
		`(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = 'cmd /c ${AGENT} real-agent --local ${args} 2> C:\\Windows\\Temp\\remowt-${log}.log' }).ReturnValue`,
	);
	assertEquals(started.trim(), '0', `starting the agent with ${args}`);
}

function guestLog(log: string): Promise<string> {
	return run(
		`Get-Content C:\\Windows\\Temp\\remowt-${log}.log -ErrorAction SilentlyContinue`,
	);
}

async function pings(count: number): Promise<number> {
	const counted = await run(
		`@(Get-CimInstance Win32_Process -Filter "Name='PING.EXE'" | Where-Object { $_.CommandLine -like '*-n ${count} *' }).Count`,
	);
	return Number(counted.trim());
}

async function session(link: HostLink, log: string): Promise<Address> {
	try {
		return await within(link.connected(), STEP);
	} catch (e) {
		throw new Error(
			`no session (${e}); the agent logged:\n${await guestLog(log)}`,
		);
	}
}

function cmd(
	line: string,
	stdout: remowt.subprocess.StdioSpec.Ty = { kind: 'null' },
): remowt.subprocess.SpawnSpec.Ty {
	return {
		program: 'cmd',
		args: ['/c', line],
		env: [],
		env_clear: false,
		cwd: null,
		stdin: { kind: 'null' },
		stdout,
		stderr: { kind: 'null' },
	};
}

async function spawned(
	rpc: Rpc<Address>,
	agent: Address,
	spec: remowt.subprocess.SpawnSpec.Ty,
): Promise<remowt.subprocess.Process.Client> {
	const linked = new remowt.subprocess.Linked.Client(rpc.remote(agent));
	return await within(linked.spawn({ spec }), STEP);
}

async function spawnedDetached(
	rpc: Rpc<Address>,
	agent: Address,
	spec: remowt.subprocess.DetachedSpec.Ty,
): Promise<bigint> {
	const detached = new remowt.subprocess.Detached.Client(rpc.remote(agent));
	return await within(detached.spawn({ spec }), STEP);
}

function detachedCmd(line: string): remowt.subprocess.DetachedSpec.Ty {
	return {
		program: 'cmd',
		args: ['/c', line],
		env: [],
		env_clear: false,
		cwd: null,
		stdout: { kind: 'null' },
		stderr: { kind: 'null' },
	};
}

async function exercise(rpc: Rpc<Address>, agent: Address) {
	const fs = new remowt.fs.Service.Client(rpc.remote(agent));
	const hosts = await within(
		fs.read_file_tiny({ path: 'C:\\Windows\\System32\\drivers\\etc\\hosts' }),
		STEP,
	);
	assert(hosts.length > 0, 'the hosts file is empty');

	const [pipe, accept] = await within(rpc.remote(agent).pipe('stdout'), STEP);
	using echo = await spawned(
		rpc,
		agent,
		cmd('echo win-42', { kind: 'tunnel', value: pipe }),
	);
	const stream = await within(accept.accept(), STEP);
	assertEquals(
		(await within(new Response(stream.readable).text(), STEP)).trimEnd(),
		'win-42',
	);
	await stream.writable.close().catch(() => {});
	assertEquals(await within(echo.wait(), STEP), { kind: 'code', value: 0 });
	using seven = await spawned(rpc, agent, cmd('exit 7'));
	assertEquals(await within(seven.wait(), STEP), { kind: 'code', value: 7 });
	const detached = new remowt.subprocess.Detached.Client(rpc.remote(agent));
	const eight = await spawnedDetached(rpc, agent, detachedCmd('exit 8'));
	assertEquals(await within(detached.wait({ id: eight }), STEP), {
		kind: 'code',
		value: 8,
	});
}

async function families(
	rpc: Rpc<Address>,
	agent: Address,
	linked: number,
	detached: number,
): Promise<remowt.subprocess.Process.Client> {
	const family = (n: number) =>
		`start /b ping -n ${n} 127.0.0.1 >nul & ping -n ${n} 127.0.0.1 >nul`;
	const held = await spawned(rpc, agent, cmd(family(linked)));
	await spawnedDetached(rpc, agent, detachedCmd(family(detached)));
	await sleep(2000);
	assertEquals(await pings(linked), 2);
	assertEquals(await pings(detached), 2);
	return held;
}

const ignore = SCRIPT === undefined || DIR === undefined;

Deno.test({
	name: 'the Windows agent serves a Deno host over virtio-serial',
	ignore: ignore || SERIAL === undefined,
	async fn() {
		await prepare();
		const rpc = new Rpc<Address>(USER, rpcOptions);
		serveKeepalive(rpc);
		try {
			await startInBackground('--serial org.remowt.agent', 'ts-serial');
			let link = connectHost(
				rpc,
				await Deno.connect({ transport: 'unix', path: SERIAL! }),
			);
			const agent = await session(link, 'ts-serial');
			await exercise(rpc, agent);
			using _held = await families(rpc, agent, 607, 608);
			await sleep(HOST_SILENCE_MS + 5000);
			assertEquals(await pings(607), 2, 'an idle Deno host lost its session');

			await link[Symbol.asyncDispose]();
			const detached = Date.now();
			while (await pings(607) !== 0) {
				assert(
					Date.now() - detached < HOST_SILENCE_MS + 30_000,
					`link children outlived a detached host; the agent logged:\n${await guestLog(
						'ts-serial',
					)}`,
				);
				await sleep(1000);
			}
			console.log(
				`link children were gone ${
					Date.now() - detached
				} ms after the Deno host detached`,
			);
			assertEquals(
				await pings(608),
				2,
				'detached children died with the session',
			);

			link = connectHost(
				rpc,
				await Deno.connect({ transport: 'unix', path: SERIAL! }),
			);
			assertEquals(await session(link, 'ts-serial'), agent);
			await exercise(rpc, agent);
			await link[Symbol.asyncDispose]();
		} finally {
			rpc.close();
			await run(CLEAN_UP);
		}
	},
});

Deno.test({
	name: 'the Windows agent serves a Deno host over a named pipe',
	ignore,
	async fn() {
		await prepare();
		const rpc = new Rpc<Address>(USER, rpcOptions);
		try {
			const relay = await run(`Test-Path '${RELAY}'`);
			assertEquals(relay.trim(), 'True', `${RELAY} is not in the guest`);
			await startInBackground(`--pipe ${PIPE}`, 'ts-pipe');
			let first: Address | null = null;
			for (let round = 0; round < 2; round++) {
				const child = new Deno.Command(SCRIPT!, {
					args: [DIR!, 'ssh', `${RELAY} ${PIPE}`],
					stdin: 'piped',
					stdout: 'piped',
					stderr: 'inherit',
				}).spawn();
				const link = connectHost(rpc, {
					readable: child.stdout,
					writable: child.stdin,
					close: () => child.kill(),
				});
				try {
					const agent = await session(link, 'ts-pipe');
					if (first !== null) {
						assertEquals(agent, first, `round ${round} reached another agent`);
					}
					first = agent;
					await exercise(rpc, agent);
				} finally {
					await link[Symbol.asyncDispose]();
					await child.status;
				}
			}
		} finally {
			rpc.close();
			await run(CLEAN_UP);
		}
	},
});

const REPO = new URL('../..', import.meta.url).pathname;

async function fromFlake(attr: string, path: string): Promise<string> {
	const built = await new Deno.Command('nix', {
		args: ['build', '--no-link', '--print-out-paths', `${REPO}#${attr}`],
		stdin: 'null',
		stdout: 'piped',
		stderr: 'piped',
	}).output();
	if (!built.success) {
		throw new Error(
			`nix build .#${attr} failed: ${new TextDecoder().decode(built.stderr)}`,
		);
	}
	return `${new TextDecoder().decode(built.stdout).trim()}/${path}`;
}

const shareVm = !ignore && SERIAL !== undefined;
const SHARE_EXE = Deno.env.get('SBX_SHARE') ??
	(shareVm ? await fromFlake('sbx-share', 'bin/sbx-share') : undefined);
const WK = 'C:\\Windows\\Temp\\remowt-wk42';
const ROOT = `${WK}\\root`;
const TRACE = 'C:\\Windows\\Temp\\remowt-wk42-trace';
const SERVER = '192.168.49.1';
const SHARE_PORT = 8447;
const BACKING = `\\\\${SERVER}\\remowt\\project`;
const SHARE_ARGS =
	`--server=${SERVER} --share=remowt --port=${SHARE_PORT} --user=remowt`;
const HELLO = `${ROOT}\\hello.txt`;
const CONFIGURED = 'D:\\remowt-wk42c';
const UNC = `\\\\${SERVER}\\remowt`;
const KEPT_LAYOUT = 'C:\\ProgramData\\remowt\\share-layout.json';
const LOG_DIR = Deno.env.get('REMOWT_SHARE_LOG_DIR');

async function outputOf(
	rpc: Rpc<Address>,
	agent: Address,
	line: string,
): Promise<string> {
	const [pipe, accept] = await within(rpc.remote(agent).pipe('stdout'), STEP);
	using process = await spawned(
		rpc,
		agent,
		cmd(line, { kind: 'tunnel', value: pipe }),
	);
	const stream = await within(accept.accept(), STEP);
	const out = await within(new Response(stream.readable).text(), STEP);
	await stream.writable.close().catch(() => {});
	await within(process.wait(), STEP);
	return out.trim();
}

async function readThrough(
	rpc: Rpc<Address>,
	agent: Address,
	path: string,
): Promise<string | null> {
	const fs = new remowt.fs.Service.Client(rpc.remote(agent));
	try {
		return new TextDecoder().decode(
			await within(fs.read_file_tiny({ path }), STEP),
		);
	} catch (e) {
		if (e instanceof BifrostError) {
			return null;
		}
		throw e;
	}
}

function readsHello(rpc: Rpc<Address>, agent: Address): Promise<boolean> {
	return within(readThrough(rpc, agent, HELLO), 30_000).then(
		(read) => read === 'from the host',
		() => false,
	);
}

async function eventually(
	check: () => Promise<boolean>,
	ms: number,
): Promise<boolean> {
	const deadline = Date.now() + ms;
	while (Date.now() < deadline) {
		if (await check()) {
			return true;
		}
		await sleep(1000);
	}
	return false;
}

function randomSecret(): string {
	return btoa(
		String.fromCharCode(...crypto.getRandomValues(new Uint8Array(18))),
	).replaceAll(/[^A-Za-z0-9]/g, 'x');
}

function failureCode(text: string): string {
	return text.match(/failed \((\d+|no code)\)/)?.[1] ??
		text.match(/failed: (\d+)/)?.[1] ??
		text.match(/did not finish within [^ ]+/)?.[0] ?? text.slice(0, 80);
}

const SERVICE_EVENTS: Array<[RegExp, (m: RegExpMatchArray) => string]> = [
	[
		/the layout watch reports the share lost.*code=(Some\((\d+)\)|None)(.*started_ms=(\d+))?/,
		(m) =>
			`share-lost code=${m[2] ?? 'null'}${
				m[4]
					? ` started ${new Date(Number(m[4])).toISOString().slice(11, 22)}`
					: ''
			}`,
	],
	[
		/mapping the share failed, trying again in ([^:]+): (.*)/,
		(m) => `map failed (${failureCode(m[2])})`,
	],
	[
		/the share rejected the password, trying it again in ([^ ]+) unless the host sends another: (.*)/,
		(m) => `map rejected (${failureCode(m[2])}): retry in ${m[1]}`,
	],
	[
		/the share locked the user out, trying the newest password in ([^:]+)(: (.*))?/,
		(m) =>
			`locked out (${m[3] ? failureCode(m[3]) : 'share-lost'}): retry in ${
				m[1]
			}`,
	],
	[
		/the share locked the user out, cancelling the connection and trying the newest password in (.*)/,
		(m) => `share-lost 1909: cancelling the connection, retry in ${m[1]}`,
	],
	[
		/the (\w+) the service stopped waiting for returned (\S+) after it started/,
		(m) => `abandoned ${m[1]} returned after ${m[2]}`,
	],
	[
		/the share rejects the password, cancelling the connection/,
		() => 'share-lost 1326: cancelling the connection, retry later',
	],
	[
		/the share is connected with another password/,
		() => '1219: cancelling the connection',
	],
	[/cancelled the share's connection/, () => 'connection cancelled'],
	[
		/cancelling the share's connection failed: (.*)/,
		(m) => `unmap failed (${failureCode(m[1])})`,
	],
	[
		/a newer secret replaces the running map/,
		() => 'a newer secret replaces the running map',
	],
	[/mapped the share/, () => 'mapped'],
	[/the layout watch made the bind links/, () => 'links made'],
	[
		/share-lost from a check that started before the last map(?:.*code=Some\((\d+)\))?/,
		(m) => `share-lost ignored${m[1] ? ` (${m[1]})` : ''}`,
	],
	[/the layout watch kept the bind links in place/, () => 'links kept'],
	[
		/the layout watch could not apply the layout.*code=(Some\((\d+)\)|None)/,
		(m) => `apply-failed code=${m[2] ?? 'null'}`,
	],
	[
		/the share is lost, mapping it again with the same password/,
		() => 'lost: remap with the same password',
	],
	[/the layout watch ended/, () => 'watch ended'],
	[
		/the layout watch reported an error.*message=(.*)/,
		(m) => `error event: ${m[1].slice(0, 80)}`,
	],
	[/the service (started|is stopping)/, (m) => `service ${m[1]}`],
];

function serviceEvents(log: string, from = 0): string[] {
	const out: string[] = [];
	for (const line of log.split(/\r?\n/).slice(from)) {
		const time = line.match(/T(\d\d:\d\d:\d\d(\.\d)?)/)?.[1] ?? '?';
		for (const [re, show] of SERVICE_EVENTS) {
			const m = line.match(re);
			if (m) {
				out.push(`${time} ${show(m)}`);
				break;
			}
		}
	}
	return out;
}

function lines(text: string): number {
	return (text.match(/\n/g) ?? []).length;
}

function squeezed(entries: string[]): string[] {
	const out: string[] = [];
	let last = '';
	let first = '';
	let n = 0;
	const flush = () => {
		if (n > 0) {
			out.push(n === 1 ? `${first} ${last}` : `${first} ${last} x${n}`);
		}
	};
	for (const entry of entries) {
		const [time, ...rest] = entry.split(' ');
		const what = rest.join(' ').replace(/ \d+ms$/, '');
		if (what === last) {
			n++;
		} else {
			flush();
			first = time;
			last = what;
			n = 1;
		}
	}
	flush();
	return out;
}

function hangingListener(port: number) {
	const listener = Deno.listen({ hostname: '127.0.0.1', port });
	const held: Deno.Conn[] = [];
	const accepting = (async () => {
		for await (const conn of listener) {
			held.push(conn);
		}
	})().catch(() => {});
	return {
		accepted: () => held.length,
		async close() {
			listener.close();
			for (const conn of held) {
				try {
					conn.close();
				} catch (_) {
					continue;
				}
			}
			await accepting;
		},
	};
}

const PS_CODE =
	"function code($e) { while ($e.InnerException) { $e = $e.InnerException }; 'win32=' + ($e.HResult -band 0xFFFF) };";

const HOLDER = (name: string) =>
	`$log = '${WK}\\holder-${name}.log'
function say($m) { $m | Out-File -Append -Encoding ascii $log }
${PS_CODE}
try {
	$f = New-Object IO.FileStream('${ROOT}\\big.bin', [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite, 1, [IO.FileOptions]::WriteThrough)
	$buf = New-Object byte[] 4096
	$n = $f.Read($buf, 0, 4096)
	say "opened through the link, read $n bytes at 0"
	while (-not (Test-Path '${WK}\\${name}.go')) { Start-Sleep -Milliseconds 200 }
	try { $f.Position = 6MB; $n = $f.Read($buf, 0, 4096); say "uncached read at 6 MB: $n bytes" } catch { say ('uncached read at 6 MB failed: ' + (code $_.Exception)) }
	try { $f.Position = 7MB; $w = [Text.Encoding]::ASCII.GetBytes('held-${name}'); $f.Write($w, 0, $w.Length); $f.Flush($true); say 'write at 7 MB: ok' } catch { say ('write at 7 MB failed: ' + (code $_.Exception)) }
	try { $f.Close(); say 'closed' } catch { say ('close failed: ' + (code $_.Exception)) }
} catch { say ('open failed: ' + (code $_.Exception)) }`;

const PROBE = (name: string, interval: number) =>
	`$log = '${WK}\\probe-${name}.log'
function code($e) { while ($e.InnerException) { $e = $e.InnerException }; 'win32=' + ($e.HResult -band 0xFFFF) }
while (-not (Test-Path '${WK}\\probe-${name}.stop')) {
	$t = (Get-Date).ToUniversalTime().ToString('HH:mm:ss.f')
	$w = [Diagnostics.Stopwatch]::StartNew()
	try { [IO.File]::ReadAllText('${HELLO}') | Out-Null; $l = 'ok' } catch { $l = code $_.Exception }
	$lm = $w.ElapsedMilliseconds; $w.Restart()
	try { [IO.Directory]::GetFileSystemEntries('${BACKING}') | Out-Null; $b = 'ok' } catch { $b = code $_.Exception }
	"$t link=$l backing=$b $($lm + $w.ElapsedMilliseconds)ms" | Out-File -Append -Encoding ascii $log
	Start-Sleep -Milliseconds ${interval}
}`;

type Server =
	| { kind: 'none' }
	| { kind: 'share'; process: Deno.ChildProcess; secret: string }
	| { kind: 'hanging'; listener: ReturnType<typeof hangingListener> };

class ShareRig {
	server: Server = { kind: 'none' };
	agent: Address | null = null;
	link: HostLink | null = null;
	installed = false;
	tracing = false;
	readonly rpc = new Rpc<Address>(USER, rpcOptions);
	readonly notes: string[] = [];
	readonly failures: string[] = [];
	readonly marker = `remowt-marker-${crypto.randomUUID()}`;
	readonly cmdlines: string[] = [];
	readonly holders = new Set<string>();
	readonly started = Date.now();
	readonly layouts: Array<{ root: string; backing: string }>;

	constructor(
		readonly host: string,
		readonly secrets: string[],
		readonly configured = false,
	) {
		serveKeepalive(this.rpc);
		this.layouts = configured
			? [
				{ root: `${CONFIGURED}\\a`, backing: UNC },
				{ root: `${CONFIGURED}\\b`, backing: UNC },
			]
			: [{ root: ROOT, backing: BACKING }];
	}

	configure(root: string, secret: string) {
		return settled(
			this.guest().configure_share({
				root,
				backing: {
					server: SERVER,
					port: SHARE_PORT,
					share: 'remowt',
					user: 'remowt',
				},
				owned: ['target'],
				secret,
			}),
		);
	}

	get shared(): string {
		return `${this.host}/share`;
	}

	get shareState(): string {
		return `${this.host}/share-state`;
	}

	note(line: string) {
		const stamped = `[${
			((Date.now() - this.started) / 1000).toFixed(0)
		}s] ${line}`;
		this.notes.push(stamped);
		console.log(stamped);
	}

	async stopServer() {
		const server = this.server;
		this.server = { kind: 'none' };
		if (server.kind === 'share') {
			try {
				server.process.kill('SIGTERM');
			} catch (_) {
				return;
			}
			await server.process.status;
		} else if (server.kind === 'hanging') {
			await server.listener.close();
		}
	}

	async serve(secret: string) {
		await this.stopServer();
		await Deno.mkdir(this.shareState, { recursive: true });
		const process = new Deno.Command(SHARE_EXE!, {
			args: [
				'--dir',
				this.shared,
				'--state-dir',
				this.shareState,
				'--watch-host',
				'--listen',
				`127.0.0.1:${SHARE_PORT}`,
				'--share',
				'remowt',
				'--user',
				'remowt',
			],
			env: { SBX_SHARE_SECRET: secret },
			stdin: 'null',
			stdout: 'null',
			stderr: 'null',
		}).spawn();
		this.server = { kind: 'share', process, secret };
		await sleep(1000);
		const cmdline = await new Deno.Command('cat', {
			args: [`/proc/${process.pid}/cmdline`],
			stdout: 'piped',
			stderr: 'piped',
		}).output().then(
			(out) =>
				out.success
					? new TextDecoder().decode(out.stdout).split('\0').join(' ').trim()
					: `unreadable: ${new TextDecoder().decode(out.stderr).trim()}`,
			(e) => `unreadable: ${e}`,
		);
		this.cmdlines.push(cmdline.replaceAll(secret, '<SECRET>'));
		if (cmdline.includes(secret)) {
			this.failures.push('the host sbx-share command line held the password');
		}
	}

	async system(script: string): Promise<string> {
		return await outputOf(this.rpc, this.agent!, encoded(script));
	}

	tryWrite(path: string): Promise<string> {
		return this.system(
			`${PS_CODE} try { [IO.File]::WriteAllText('${path}', 'x'); 'ok' } catch { code $_.Exception }`,
		);
	}

	tryMkdir(path: string): Promise<string> {
		return this.system(
			`${PS_CODE} try { [IO.Directory]::CreateDirectory('${path}') | Out-Null; 'ok' } catch { code $_.Exception }`,
		);
	}

	tryRead(path: string): Promise<string> {
		return this.system(
			`${PS_CODE} try { [IO.File]::ReadAllText('${path}') | Out-Null; 'ok' } catch { code $_.Exception }`,
		);
	}

	async holderLog(name: string): Promise<string> {
		const read = await readThrough(
			this.rpc,
			this.agent!,
			`${WK}\\holder-${name}.log`,
		);
		return (read ?? '').trim().replaceAll(/\r?\n/g, ' | ');
	}

	async holder(name: string) {
		this.holders.add(name);
		await spawnedDetached(
			this.rpc,
			this.agent!,
			{
				program: 'powershell',
				args: [
					'-NoProfile',
					'-NonInteractive',
					'-EncodedCommand',
					encoded(HOLDER(name)).split(' ').pop()!,
				],
				env: [],
				env_clear: false,
				cwd: null,
				stdout: { kind: 'null' },
				stderr: { kind: 'null' },
			},
		);
		await eventually(
			async () => /opened|failed/.test(await this.holderLog(name)),
			30_000,
		);
	}

	async release(name: string): Promise<string> {
		this.holders.delete(name);
		await outputOf(this.rpc, this.agent!, `echo go> ${WK}\\${name}.go`);
		await eventually(
			async () => /closed|failed/.test(await this.holderLog(name)),
			60_000,
		);
		return await this.holderLog(name);
	}

	async hang() {
		await this.stopServer();
		const listener = hangingListener(SHARE_PORT);
		this.server = { kind: 'hanging', listener };
		return listener;
	}

	log(): Promise<string> {
		return guestLog('service');
	}

	guest() {
		return new remowt.guest.Service.Client(this.rpc.remote(this.agent!));
	}

	async mapsStarted(): Promise<number> {
		return (await this.log()).split('\n').filter((line) =>
			line.includes('starting a map of the share')
		).length;
	}

	async probe(name: string, interval: number) {
		const probe = await within(
			new remowt.subprocess.Linked.Client(this.rpc.remote(this.agent!))
				.spawn({
					spec: {
						program: 'powershell',
						args: [
							'-NoProfile',
							'-NonInteractive',
							'-EncodedCommand',
							encoded(PROBE(name, interval)).split(' ').pop()!,
						],
						env: [],
						env_clear: false,
						cwd: null,
						stdin: { kind: 'null' },
						stdout: { kind: 'null' },
						stderr: { kind: 'null' },
					},
				}),
			STEP,
		);
		return {
			stop: async () => {
				await outputOf(
					this.rpc,
					this.agent!,
					`echo stop> ${WK}\\probe-${name}.stop`,
				);
				await sleep(interval + 3000);
				const read = await readThrough(
					this.rpc,
					this.agent!,
					`${WK}\\probe-${name}.log`,
				);
				probe.dispose();
				return squeezed((read ?? '').split(/\r?\n/).filter((l) => l !== ''));
			},
		};
	}

	async install() {
		assertEquals(
			(await run('sc.exe query remowt-agent | Select-Object -First 1'))
				.includes('1060'),
			true,
			'a remowt-agent service is already installed',
		);
		await Deno.mkdir(`${this.shared}/project`, { recursive: true });
		await Deno.writeTextFile(
			`${this.shared}/project/hello.txt`,
			'from the host',
		);
		const big = new Uint8Array(8 << 20);
		for (let at = 0; at < big.length; at += 65536) {
			crypto.getRandomValues(big.subarray(at, at + 65536));
		}
		await Deno.writeFile(`${this.shared}/project/big.bin`, big);
		await prepare();
		await run(`New-Item -ItemType Directory -Force ${WK},${TRACE} | Out-Null`);
		const traced = await run(
			`logman start "NT Kernel Logger" -p "Windows Kernel Trace" "(process)" -o ${TRACE}\\proc.etl -ets`,
		);
		this.tracing = traced.includes('successfully');
		assert(this.tracing, `the process trace did not start: ${traced}`);
		this.installed = true;
		const layout = this.configured
			? ''
			: ` --layout-root ${ROOT} --layout-backing ${BACKING} --layout-owned target --share-server ${SERVER} --share-name remowt --share-port ${SHARE_PORT} --share-user remowt`;
		const installedText = await run(
			`& '${AGENT}' service install --serial org.remowt.agent --log C:\\Windows\\Temp\\remowt-service.log${layout} 2>&1 | Out-String; "exit $LASTEXITCODE"`,
		);
		assert(installedText.includes('exit 0'), installedText);
		this.link = connectHost(
			this.rpc,
			await Deno.connect({ transport: 'unix', path: SERIAL! }),
		);
		this.agent = await session(this.link, 'service');
		await outputOf(this.rpc, this.agent, `echo ${this.marker}`);
	}

	async teardown() {
		const teardown: string[] = [];
		const step = async (what: string, f: () => Promise<string | void>) => {
			try {
				const result = await f();
				teardown.push(`${what}: ${result ?? 'ok'}`);
			} catch (e) {
				teardown.push(`${what}: FAILED ${e}`);
			}
		};
		for (const name of [...this.holders]) {
			await step(`release holder ${name}`, () => this.release(name));
		}
		teardown.push(
			`host sbx-share command lines: ${this.cmdlines.join(' || ')}`,
		);
		if (this.tracing) {
			await step(
				'stop the trace',
				() => run('logman stop "NT Kernel Logger" -ets'),
			);
			await step('scan the trace', async () => {
				const secrets = this.secrets.map((s, i) =>
					`"secret${i}=" + ([regex]::Matches($x, [regex]::Escape('${s}'))).Count`
				).join('; ');
				const scan = await run(
					`tracerpt ${TRACE}\\proc.etl -o ${TRACE}\\proc.xml -of XML -y | Out-Null; $x = Get-Content -Raw ${TRACE}\\proc.xml; "guestfs=" + ([regex]::Matches($x, 'sbx-guestfs.exe')).Count; "icacls=" + ([regex]::Matches($x, 'icacls.exe')).Count; ${secrets}; "marker=" + ([regex]::Matches($x, [regex]::Escape('${this.marker}'))).Count; "commandlines=" + ([regex]::Matches($x, 'CommandLine')).Count`,
				);
				const found = scan.trim().replaceAll(/\r?\n/g, ', ');
				this.note(`process trace: ${found}`);
				if (/secret\d+=[1-9]/.test(scan)) {
					this.failures.push('a process command line held a password');
				}
				if (!/marker=[1-9]/.test(scan)) {
					this.failures.push('the trace missed the marker process');
				}
				if (/guestfs=[1-9]|icacls=[1-9]/.test(scan)) {
					this.failures.push('the trace saw sbx-guestfs.exe or icacls.exe run');
				}
				return found;
			});
		}
		let linkGone = false;
		if (this.installed) {
			const layoutAgent = this.link?.agent ?? null;
			await step(
				'stop the service and its watch',
				() =>
					run(
						'Stop-Service remowt-agent -Force; (Get-Service remowt-agent).Status',
					),
			);
			if (LOG_DIR !== undefined) {
				await step('keep the service log', async () => {
					const log = await this.log();
					const path = `${LOG_DIR}/service-${this.started}.log`;
					await Deno.writeTextFile(path, log);
					return `${lines(log)} lines in ${path}`;
				});
			}
			await step(
				'uninstall the layout service',
				() => run(`& '${AGENT}' service uninstall 2>&1 | Out-String`),
			);
			if (this.configured) {
				await step('delete the kept layout', async () => {
					await run(
						`Remove-Item -Force -ErrorAction SilentlyContinue ${KEPT_LAYOUT}`,
					);
					return (await run(`Test-Path ${KEPT_LAYOUT}`)).trim();
				});
			}
			await step('install a plain service for the teardown', async () => {
				for (let attempt = 0; attempt < 10; attempt++) {
					const out = await run(
						`& '${AGENT}' service install --serial org.remowt.agent --log C:\\Windows\\Temp\\remowt-service.log 2>&1 | Out-String; "exit $LASTEXITCODE"`,
					);
					if (out.includes('exit 0')) {
						return out.trim();
					}
					await sleep(2000);
				}
				throw new Error('the plain service would not install');
			});
			if (this.link === null) {
				this.link = connectHost(
					this.rpc,
					await Deno.connect({ transport: 'unix', path: SERIAL! }),
				);
			}
			let plain: Address | null = null;
			await step('reach the plain service', async () => {
				const found = (await within(
					this.link!.waitFor((a) =>
						a !== null && (layoutAgent === null ||
							('conn' in a && 'conn' in layoutAgent &&
								a.conn !== layoutAgent.conn))
					),
					STEP * 2,
				))!;
				const guest = new remowt.guest.Service.Client(this.rpc.remote(found));
				await assertRejects(
					() => within(guest.map_share({ secret: 'x' }), STEP),
					remowt.guest.NoShare.Error,
				);
				plain = found;
				return JSON.stringify(found);
			});
			if (plain !== null) {
				const agent: Address = plain;
				let gone = 0;
				for (const { root, backing } of this.layouts) {
					await step(
						`remove the bind link of ${root}`,
						() =>
							outputOf(
								this.rpc,
								agent,
								`${AGENT} remove-layout --root ${root} --backing ${backing} 2>&1`,
							),
					);
					await step(`remove it again`, async () => {
						const again = await outputOf(
							this.rpc,
							agent,
							`${AGENT} remove-layout --root ${root} --backing ${backing} 2>&1`,
						);
						assert(again.includes('"removed":false'), again);
						return again;
					});
					await step(`${root} lists only target`, async () => {
						const fs = new remowt.fs.Service.Client(this.rpc.remote(agent));
						const list = await within(
							settled(fs.read_dir_raw({ path: root })),
							STEP,
						);
						const names = list.kind === 'ok'
							? list.value.map((p) => p.split('\\').pop())
							: [];
						assertEquals(names, ['target']);
						gone++;
						return JSON.stringify(names);
					});
				}
				linkGone = gone === this.layouts.length;
				await step(
					'unmap',
					() =>
						outputOf(
							this.rpc,
							agent,
							`${AGENT} unmap-share ${SHARE_ARGS.replaceAll('=', ' ')} 2>&1`,
						),
				);
				if (linkGone) {
					await step('delete the scratch directory', async () => {
						await outputOf(this.rpc, agent, `rmdir /s /q ${WK}`);
						return (await run(`Test-Path ${WK}`)).trim();
					});
					if (this.configured) {
						await step('delete the configured roots', async () => {
							await outputOf(this.rpc, agent, `rmdir /s /q ${CONFIGURED}`);
							return (await run(`Test-Path ${CONFIGURED}`)).trim();
						});
					}
				}
			}
			await step(
				'uninstall the plain service',
				() => run(`& '${AGENT}' service uninstall 2>&1 | Out-String`),
			);
			await step('no service left', async () => {
				const query = await run('sc.exe query remowt-agent | Out-String');
				if (!query.includes('1060')) {
					await run('sc.exe stop remowt-agent; sc.exe delete remowt-agent');
				}
				return (await run('sc.exe query remowt-agent | Out-String')).includes(
						'1060',
					)
					? '1060'
					: 'STILL INSTALLED';
			});
		}
		await step('delete the trace', async () => {
			await run(
				`Remove-Item -Recurse -Force ${TRACE} -ErrorAction SilentlyContinue`,
			);
			return (await run(`Test-Path ${TRACE}`)).trim();
		});
		if (!linkGone) {
			teardown.push(`left ${WK} in place: the link was not verified gone`);
		}
		await this.link?.[Symbol.asyncDispose]();
		this.rpc.close();
		await run(CLEAN_UP);
		await step('stop the host server', async () => {
			const kind = this.server.kind;
			await this.stopServer();
			return `stopped ${kind}`;
		});
		await Deno.remove(this.host, { recursive: true });
		console.log(`teardown:\n  ${teardown.join('\n  ')}`);
		console.log(`notes:\n  ${this.notes.join('\n  ')}`);
	}
}

async function withRig(
	secrets: string[],
	body: (rig: ShareRig) => Promise<void>,
	configured = false,
) {
	const rig = new ShareRig(await Deno.makeTempDir(), secrets, configured);
	try {
		await rig.install();
		await body(rig);
	} catch (e) {
		rig.failures.push(`stopped: ${e instanceof Error ? e.message : e}`);
		rig.note(`STOPPED: ${e instanceof Error ? e.stack : e}`);
	} finally {
		await rig.teardown();
	}
	assertEquals(rig.failures, []);
}

const shareTest = {
	ignore: ignore || SERIAL === undefined || SHARE_EXE === undefined,
	sanitizeResources: false,
	sanitizeOps: false,
};

function since(start: number): string {
	return `${((Date.now() - start) / 1000).toFixed(1)} s`;
}

async function readsWithin(rig: ShareRig, ms: number): Promise<boolean> {
	const deadline = Date.now() + ms;
	while (Date.now() < deadline) {
		if (await readsHello(rig.rpc, rig.agent!)) {
			return true;
		}
		await sleep(1000);
	}
	return false;
}

async function newSession(rig: ShareRig, previous: Address): Promise<Address> {
	try {
		return (await within(
			rig.link!.waitFor((a) =>
				a !== null && 'conn' in a && 'conn' in previous &&
				a.conn !== previous.conn
			),
			STEP * 2,
		))!;
	} catch (e) {
		rig.note(
			`no new session (${e}): ${
				(await run(
					"(Get-Service remowt-agent).Status; Get-CimInstance Win32_Process -Filter \"Name='remowt-agent.exe'\" | ForEach-Object { 'agent ' + $_.ProcessId + ' ' + $_.CreationDate }; Get-Content C:\\Windows\\Temp\\remowt-service.log -Tail 8",
				)).trim().replaceAll(/\r?\n/g, ' | ')
			}`,
		);
		throw e;
	}
}

async function restartService(rig: ShareRig): Promise<string> {
	const out = await run(
		'$t = [Diagnostics.Stopwatch]::StartNew(); Stop-Service remowt-agent; $stopped = $t.ElapsedMilliseconds; $status = (Get-Service remowt-agent).Status; $left = @(Get-Process remowt-agent -ErrorAction SilentlyContinue).Count; "Stop-Service returned after $stopped ms: $status, $left agent processes"; $t.Restart(); Start-Service remowt-agent; "Start-Service returned after $($t.ElapsedMilliseconds) ms: $((Get-Service remowt-agent).Status)"',
	);
	const text = out.trim().replaceAll(/\r?\n/g, ' | ');
	rig.note(`restart: ${text}`);
	if (
		!/Stop-Service returned after \d+ ms: Stopped, 0 agent processes/.test(text)
	) {
		rig.failures.push(
			`Stop-Service returned before the service stopped: ${text}`,
		);
	}
	return text;
}

function answers(rig: ShareRig, secret: string) {
	const results: Array<{ result: ShareResult | Error; at: number }> = [];
	const stop = keepShareMapped(
		rig.rpc,
		rig.link!,
		secret,
		(_agent, result) => results.push({ result, at: Date.now() }),
	);
	const next = async (n: number, ms: number) =>
		await eventually(() => Promise.resolve(results.length >= n), ms)
			? results[n - 1]
			: null;
	return { results, stop, next };
}

Deno.test({
	...shareTest,
	name: 'the Windows service maps its share from the host secret',
	async fn() {
		const secret = randomSecret();
		const wrongs = ['hang-a', 'hang-b', 'not-the-password'];
		await withRig([secret, ...wrongs], async (rig) => {
			const listener = await rig.hang();
			const timed = (value: string) => {
				const at = Date.now();
				return settled(rig.guest().map_share({ secret: value })).then((r) => ({
					r,
					ms: Date.now() - at,
				}));
			};
			const mapsBefore = await rig.mapsStarted();
			const first = timed('hang-a');
			assert(
				await eventually(
					async () => (await rig.mapsStarted()) > mapsBefore,
					20_000,
				),
				'no map started',
			);
			await sleep(3000);
			const replacedAt = Date.now();
			const second = timed('hang-b');
			const replaced = await eventually(
				async () => (await rig.mapsStarted()) > mapsBefore + 1,
				10_000,
			);
			rig.note(
				`a new secret started its map while the first one hung: ${replaced} within ${
					since(replacedAt)
				}`,
			);
			if (!replaced) {
				rig.failures.push('a new secret did not start its map at once');
			}
			const one = await within(first, 120_000);
			const two = await within(second, 120_000);
			rig.note(
				`first map answered after ${one.ms} ms: ${answered(one.r)}`,
			);
			rig.note(
				`second map answered after ${two.ms} ms: ${answered(two.r)}`,
			);
			rig.note(
				`maps started: ${
					(await rig.mapsStarted()) - mapsBefore
				}, the silent listener held ${listener.accepted()} connections`,
			);

			await rig.serve(secret);
			const wrongFrom = lines(await rig.log());
			const wrong = await within(
				settled(rig.guest().map_share({ secret: 'not-the-password' })),
				120_000,
			);
			rig.note(`wrong password answered: ${answered(wrong)}`);
			await sleep(25_000);
			const afterWrong = serviceEvents(await rig.log(), wrongFrom);
			rig.note(`25 s after the wrong password: ${afterWrong.join('; ')}`);

			const right = answers(rig, secret);
			const answeredRight = await right.next(1, 120_000);
			rig.note(
				`right password answered: ${answered(answeredRight?.result)}`,
			);
			assert(
				await readsWithin(rig, STEP),
				`no bind link; the service logged:\n${await rig.log()}`,
			);
			await outputOf(
				rig.rpc,
				rig.agent!,
				`echo guest> ${ROOT}\\from-guest.txt`,
			);
			await outputOf(
				rig.rpc,
				rig.agent!,
				`echo local> ${ROOT}\\target\\local.txt`,
			);
			assertEquals(
				(await Deno.readTextFile(`${rig.shared}/project/from-guest.txt`))
					.trim(),
				'guest',
			);
			assertEquals(
				await Deno.stat(`${rig.shared}/project/target/local.txt`).then(
					() => true,
					() => false,
				),
				false,
				'a file in the owned target reached the share',
			);
			rig.note('mapped, linked, read and written through the link');

			const restartFrom = lines(await rig.log());
			await rig.holder('h1');
			rig.note(`holder h1: ${await rig.holderLog('h1')}`);
			const before = right.results.length;
			const restartAt = Date.now();
			const previous = rig.agent!;
			await restartService(rig);
			rig.agent = await newSession(rig, previous);
			const reSent = await right.next(before + 1, 120_000);
			rig.note(
				`Stop/Start-Service: re-sent password answered after ${
					reSent ? ((reSent.at - restartAt) / 1000).toFixed(1) : '?'
				} s: ${answered(reSent?.result)}; reads ${await readsWithin(
					rig,
					STEP,
				)}`,
			);
			rig.note(`holder h1 after the restart: ${await rig.release('h1')}`);
			const held = new TextDecoder().decode(
				(await Deno.readFile(`${rig.shared}/project/big.bin`)).subarray(
					7 << 20,
					(7 << 20) + 7,
				),
			);
			rig.note(`host bytes at 7 MB: ${JSON.stringify(held)}`);
			if (held !== 'held-h1') {
				rig.failures.push('the held handle did not write after the restart');
			}
			const killedPrevious = rig.agent!;
			const killedAt = Date.now();
			const pid = (await run('(Get-Process remowt-agent).Id')).trim();
			await spawnedDetached(
				rig.rpc,
				rig.agent!,
				detachedCmd(`taskkill /F /PID ${pid}`),
			);
			rig.agent = await newSession(rig, killedPrevious);
			const reSentKill = await right.next(before + 2, 120_000);
			rig.note(
				`killed process: re-sent password answered after ${
					reSentKill ? ((reSentKill.at - killedAt) / 1000).toFixed(1) : '?'
				} s: ${answered(reSentKill?.result)}; reads ${await readsWithin(
					rig,
					STEP,
				)}`,
			);
			const restartEvents = serviceEvents(await rig.log(), restartFrom);
			rig.note(`restarts: ${restartEvents.join('; ')}`);
			if (
				restartEvents.some((e) =>
					e.includes('1219') || e.includes('links made')
				)
			) {
				rig.failures.push(
					'a restart cancelled the connection or made the link again',
				);
			}

			const outageFrom = lines(await rig.log());
			const outage = await rig.probe('outage', 1000);
			await sleep(3000);
			await rig.stopServer();
			const down = Date.now();
			rig.note('sbx-share stopped');
			await sleep(10_000);
			rig.note(
				`10 s into the outage, as SYSTEM: write ${await rig.tryWrite(
					`${ROOT}\\outage.txt`,
				)}, read ${await rig.tryRead(HELLO)}`,
			);
			await sleep(Math.max(0, 30_000 - (Date.now() - down)));
			await rig.serve(secret);
			const up = Date.now();
			rig.note('sbx-share started again');
			const back = await readsWithin(rig, 90_000);
			rig.note(
				`the link reads again: ${back}, ${
					since(up)
				} after the server came back`,
			);
			await sleep(15_000);
			rig.note(
				`outage, service: ${
					serviceEvents(await rig.log(), outageFrom).join('; ')
				}`,
			);
			const outageProbe = await outage.stop();
			rig.note(`outage, probe: ${outageProbe.join('; ')}`);
			const outageWritten = await Deno.stat(`${rig.shared}/project/outage.txt`)
				.then(
					() => true,
					() => false,
				);
			rig.note(`outage.txt reached the host afterwards: ${outageWritten}`);
			if (
				outageProbe.some((e) =>
					e.includes('link=win32=2 ') || e.includes('link=win32=3 ')
				)
			) {
				rig.failures.push('the link was gone during the outage');
			}
			if (!back) {
				rig.failures.push('the link did not read after the outage');
			}

			const duringFrom = lines(await rig.log());
			await rig.stopServer();
			rig.note('sbx-share stopped for a restart during the outage');
			await sleep(5000);
			const duringBefore = right.results.length;
			const duringAt = Date.now();
			const duringPrevious = rig.agent!;
			await restartService(rig);
			rig.agent = await newSession(rig, duringPrevious);
			const duringAnswer = await right.next(duringBefore + 1, 120_000);
			rig.note(
				`restart during the outage: answered after ${
					duringAnswer ? ((duringAnswer.at - duringAt) / 1000).toFixed(1) : '?'
				} s: ${answered(duringAnswer?.result)}; read as SYSTEM ${await rig
					.tryRead(HELLO)}`,
			);
			await rig.serve(secret);
			const duringUp = Date.now();
			const duringBack = await readsWithin(rig, 90_000);
			rig.note(
				`the link reads again: ${duringBack}, ${
					since(duringUp)
				} after the server came back`,
			);
			const duringEvents = serviceEvents(await rig.log(), duringFrom);
			rig.note(
				`restart during the outage, service: ${duringEvents.join('; ')}`,
			);
			if (!duringEvents.some((e) => e.includes('links kept'))) {
				rig.failures.push(
					'no applied with kept:true after the restart during the outage',
				);
			}
			if (duringEvents.some((e) => e.includes('links made'))) {
				rig.failures.push('the restart during the outage made the link again');
			}
			if (!duringBack) {
				rig.failures.push(
					'the link did not read after the restart during the outage',
				);
			}
			right.stop();
		});
	},
});

Deno.test({
	...shareTest,
	name: 'the Windows service maps its share again after its password changes',
	async fn() {
		const a = randomSecret();
		const b = randomSecret();
		const c = randomSecret();
		await withRig([a, b, c], async (rig) => {
			await rig.serve(a);
			const withA = answers(rig, a);
			rig.note(
				`A answered: ${answered((await withA.next(1, 120_000))?.result)}`,
			);
			assert(await readsWithin(rig, STEP), 'the link does not read with A');
			const probe = await rig.probe('password', 1000);
			await sleep(3000);

			const fastFrom = lines(await rig.log());
			await rig.serve(b);
			withA.stop();
			const sentB = Date.now();
			const withB = answers(rig, b);
			const answerB = await withB.next(1, 150_000);
			rig.note(
				`B sent at once: answered after ${
					answerB ? ((answerB.at - sentB) / 1000).toFixed(1) : '?'
				} s: ${answered(answerB?.result)}`,
			);
			const readsB = await readsWithin(rig, 180_000);
			rig.note(`B: the link reads ${readsB}, ${since(sentB)} after B was sent`);
			await sleep(15_000);
			rig.note(
				`B, service: ${serviceEvents(await rig.log(), fastFrom).join('; ')}`,
			);

			const slowFrom = lines(await rig.log());
			await rig.serve(c);
			const changedC = Date.now();
			rig.note(
				'sbx-share now has password C; the host waits 75 s before sending it',
			);
			const noticedC = (async () => {
				while (Date.now() - changedC < 74_000) {
					if (
						serviceEvents(await rig.log(), slowFrom).some((e) =>
							e.includes('share-lost')
						)
					) {
						return Date.now() - changedC;
					}
					await sleep(1000);
				}
				return undefined;
			})();
			await sleep(10_000);
			rig.note(
				`10 s after the change, as SYSTEM: read ${await rig.tryRead(
					HELLO,
				)}, write ${await rig
					.tryWrite(`${ROOT}\\changed.txt`)}`,
			);
			await sleep(Math.max(0, 75_000 - (Date.now() - changedC)));
			const noticed = await noticedC;
			rig.note(
				`the change to C was noticed ${
					noticed === undefined
						? 'not within 74 s'
						: `${(noticed / 1000).toFixed(1)} s after it`
				}`,
			);
			if (noticed === undefined || noticed > 15_000) {
				rig.failures.push(
					'the second password change was not noticed within 15 s',
				);
			}
			rig.note(
				`75 s after the change: ${
					serviceEvents(await rig.log(), slowFrom).join('; ')
				}`,
			);
			withB.stop();
			const sentC = Date.now();
			const withC = answers(rig, c);
			const answerC = await withC.next(1, 150_000);
			rig.note(
				`C sent: answered after ${
					answerC ? ((answerC.at - sentC) / 1000).toFixed(1) : '?'
				} s: ${answered(answerC?.result)}`,
			);
			const readsC = await readsWithin(rig, 180_000);
			rig.note(`C: the link reads ${readsC}, ${since(sentC)} after C was sent`);
			await sleep(5000);
			const slowEvents = serviceEvents(await rig.log(), slowFrom);
			rig.note(`C, service: ${slowEvents.join('; ')}`);
			const passwordProbe = await probe.stop();
			rig.note(`probe: ${passwordProbe.join('; ')}`);
			const all = serviceEvents(await rig.log(), fastFrom);
			if (all.some((e) => e.includes('1909'))) {
				rig.failures.push('the server locked the user out');
			}
			if (
				passwordProbe.some((e) =>
					e.includes('link=win32=2 ') || e.includes('link=win32=3 ')
				)
			) {
				rig.failures.push('the link was gone during a password change');
			}
			if (!readsB || !readsC) {
				rig.failures.push('the link did not read with a new password');
			}
			withC.stop();
		});
	},
});

Deno.test({
	...shareTest,
	name: 'the Windows service answers only once the link is made',
	async fn() {
		const secret = randomSecret();
		await withRig([secret], async (rig) => {
			await rig.serve(secret);
			const asked = answers(rig, secret);
			const first = await asked.next(1, 120_000);
			rig.note(`first map answered: ${answered(first?.result)}`);
			const order = serviceEvents(await rig.log()).filter((e) =>
				e.endsWith(' mapped') || e.includes('links made')
			);
			rig.note(`mapped before linked: ${order.join('; ')}`);
			assert(await readsWithin(rig, STEP), 'the link does not read');
			rig.note(
				`remove the link as SYSTEM: ${await outputOf(
					rig.rpc,
					rig.agent!,
					`${AGENT} remove-layout --root ${ROOT} --backing ${BACKING} 2>&1`,
				)}`,
			);
			const file = await rig.tryWrite(`${ROOT}\\unlinked.txt`);
			const dir = await rig.tryMkdir(`${ROOT}\\unlinked-dir`);
			rig.note(
				`unlinked root, as SYSTEM: create a file ${file}, a directory ${dir}, read hello.txt ${await rig
					.tryRead(HELLO)}`,
			);
			if (file === 'ok' || dir === 'ok') {
				rig.failures.push('SYSTEM created something in the unlinked root');
			}

			const restartFrom = lines(await rig.log());
			await rig.stopServer();
			rig.note('sbx-share stopped');
			const before = asked.results.length;
			const restartAt = Date.now();
			const previous = rig.agent!;
			await restartService(rig);
			rig.agent = await newSession(rig, previous);
			const down = await asked.next(before + 1, 150_000);
			rig.note(
				`restarted with the server down and no link: answered after ${
					down ? ((down.at - restartAt) / 1000).toFixed(1) : '?'
				} s: ${answered(down?.result)}`,
			);
			if (down === null || (down.at - restartAt) > 95_000) {
				rig.failures.push('no answer within the limit with the server down');
			}
			await sleep(5000);
			await rig.serve(secret);
			const up = Date.now();
			const back = await readsWithin(rig, 120_000);
			rig.note(
				`the link reads ${back}, ${since(up)} after the server came back`,
			);
			const resend = await within(
				settled(rig.guest().map_share({ secret })),
				STEP,
			);
			rig.note(`a request after that: ${answered(resend)}`);
			rig.note(
				`service: ${serviceEvents(await rig.log(), restartFrom).join('; ')}`,
			);
			if (!back) {
				rig.failures.push('the link was not made after the server came back');
			}
			asked.stop();
		});
	},
});

Deno.test({
	...shareTest,
	name: 'the Windows service takes its layout from the host and keeps it',
	async fn() {
		const secret = randomSecret();
		await withRig([secret, 'hang-a', 'hang-b'], async (rig) => {
			const [a, b] = rig.layouts.map((l) => l.root);

			const listener = await rig.hang();
			const before = await rig.mapsStarted();
			const hungAt = Date.now();
			const hung = await within(rig.configure(a, 'hang-a'), 120_000);
			rig.note(
				`configured with a silent server: answered after ${since(hungAt)}: ${
					answered(hung)
				}`,
			);
			if (!answered(hung).includes('did not finish')) {
				rig.failures.push('the hung map was not answered after its bound');
			}
			await sleep(15_000);
			const held = (await rig.mapsStarted()) - before;
			rig.note(`maps started 15 s after the bound: ${held}`);
			if (held !== 1) {
				rig.failures.push(
					`the hung password was mapped again while its map ran: ${held} maps`,
				);
			}
			const resentAt = Date.now();
			const resent = await within(
				settled(rig.guest().map_share({ secret: 'hang-a' })),
				STEP,
			);
			rig.note(
				`the hung password sent again: answered after ${since(resentAt)}: ${
					answered(resent)
				}`,
			);
			if (!answered(resent).includes('still runs')) {
				rig.failures.push(
					'the hung password sent again was not answered at once',
				);
			}
			const otherAt = Date.now();
			const other = settled(rig.guest().map_share({ secret: 'hang-b' }));
			const started = await eventually(
				async () => (await rig.mapsStarted()) - before >= 2,
				10_000,
			);
			rig.note(
				`a new password started its map while the first hung: ${started} within ${
					since(otherAt)
				}`,
			);
			if (!started) {
				rig.failures.push('a new password waited for the hung map');
			}
			rig.note(
				`the new password answered: ${answered(await within(other, 120_000))}`,
			);
			rig.note(`the silent listener held ${listener.accepted()} connections`);

			await rig.serve(secret);
			const returned = await eventually(
				async () =>
					((await rig.log()).match(/stopped waiting for returned/g) ?? [])
						.length >= 2,
				60_000,
			);
			rig.note(
				`both abandoned maps returned once the server answered: ${returned}`,
			);
			const configuredAt = Date.now();
			const first = await within(rig.configure(a, secret), 120_000);
			rig.note(
				`configured ${a}: after ${since(configuredAt)}: ${answered(first)}`,
			);
			assertEquals(first.kind, 'ok', answered(first));
			const readsA = await eventually(
				async () => (await rig.tryRead(`${a}\\project\\hello.txt`)) === 'ok',
				STEP,
			);
			rig.note(`${a} reads the share: ${readsA}`);
			if (!readsA) rig.failures.push(`${a} does not read the share`);
			const keptA = (await readThrough(rig.rpc, rig.agent!, KEPT_LAYOUT)) ?? '';
			rig.note(`kept layout: ${keptA.trim()}`);
			if (!keptA.includes('remowt-wk42c\\\\a') || keptA.includes(secret)) {
				rig.failures.push(
					`the kept layout is not A without the secret: ${keptA}`,
				);
			}

			const changedAt = Date.now();
			const second = await within(rig.configure(b, secret), 120_000);
			rig.note(
				`configured ${b}: after ${since(changedAt)}: ${answered(second)}`,
			);
			assertEquals(second.kind, 'ok', answered(second));
			const readsB = await eventually(
				async () => (await rig.tryRead(`${b}\\project\\hello.txt`)) === 'ok',
				STEP,
			);
			const oldA = await rig.tryRead(`${a}\\project\\hello.txt`);
			rig.note(`${b} reads the share: ${readsB}; ${a} reads: ${oldA}`);
			if (!readsB) rig.failures.push(`${b} does not read the share`);
			if (oldA === 'ok') rig.failures.push(`${a} still reads the share`);
			await sleep(5000);
			const fs = new remowt.fs.Service.Client(rig.rpc.remote(rig.agent!));
			const listA = await within(settled(fs.read_dir_raw({ path: a })), STEP);
			const namesA = listA.kind === 'ok'
				? listA.value.map((p) => p.split('\\').pop())
				: [];
			rig.note(`${a} 5 s after the change lists ${JSON.stringify(namesA)}`);
			if (JSON.stringify(namesA) !== '["target"]') {
				rig.failures.push(
					`the old root was linked again: ${JSON.stringify(namesA)}`,
				);
			}
			const change = serviceEvents(await rig.log()).filter((e) =>
				e.includes('removed') || e.includes('links')
			);
			rig.note(`layout change, service: ${change.slice(-6).join('; ')}`);

			await rig.stopServer();
			const previous = rig.agent!;
			const removedB = await outputOf(
				rig.rpc,
				rig.agent!,
				`${AGENT} remove-layout --root ${b} --backing ${UNC} 2>&1`,
			);
			rig.note(`removed the link of ${b} as a boot would: ${removedB}`);
			const logFrom = lines(await rig.log());
			await restartService(rig);
			rig.agent = await newSession(rig, previous);
			const keptStart = await eventually(
				async () =>
					(await rig.log()).split('\n').slice(logFrom).some((l) =>
						l.includes('starting the layout watch with the kept layout')
					),
				STEP,
			);
			rig.note(
				`the restarted service started the kept layout's watch at once: ${keptStart}`,
			);
			if (!keptStart) {
				rig.failures.push('the kept layout was not watched at start');
			}
			await sleep(3000);
			const write = await rig.tryWrite(`${b}\\before-the-host.txt`);
			const mkdir = await rig.tryMkdir(`${b}\\before-the-host`);
			rig.note(
				`before the host sent a secret, as SYSTEM: create a file ${write}, a directory ${mkdir}`,
			);
			if (write !== 'win32=5' || mkdir !== 'win32=5') {
				rig.failures.push(
					'the kept root took local writes before the host sent a secret',
				);
			}
			await rig.serve(secret);
			const remapAt = Date.now();
			const remapped = await within(
				settled(rig.guest().map_share({ secret })),
				120_000,
			);
			rig.note(
				`the secret sent after the restart: ${since(remapAt)}: ${
					answered(remapped)
				}`,
			);
			const readsAgain = await eventually(
				async () => (await rig.tryRead(`${b}\\project\\hello.txt`)) === 'ok',
				STEP,
			);
			rig.note(`${b} reads the share again: ${readsAgain}`);
			if (!readsAgain) {
				rig.failures.push(`${b} does not read after the restart`);
			}

			const volume = await run(
				`& '${AGENT}' prepare-volume --drive D 2>&1 | Out-String; "exit $LASTEXITCODE"`,
			);
			rig.note(`prepare-volume: ${volume.trim().replaceAll(/\r?\n/g, ' ')}`);
			if (!volume.includes('"bindflt"') || !volume.includes('exit 0')) {
				rig.failures.push(
					'prepare-volume did not report bindflt allowed on D:',
				);
			}
		}, true);
	},
});
