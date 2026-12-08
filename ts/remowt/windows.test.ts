import { assert, assertEquals } from '@std/assert';
import { Rpc } from '@deltarocks/bifrostlink';
import { type Address, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import { connectHost, type HostLink, serveKeepalive } from './session.ts';
import { sleep, within } from './testing.ts';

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
	lifetime: remowt.subprocess.Lifetime.Ty,
): Promise<remowt.subprocess.ProcId.Ty> {
	const sub = new remowt.subprocess.Service.Client(rpc.remote(agent));
	const result = await within(sub.spawn_with({ spec, lifetime }), STEP);
	if (result.kind !== 'ok') {
		throw new Error(`spawn failed: ${String(result.value)}`);
	}
	return result.value;
}

async function status(
	rpc: Rpc<Address>,
	agent: Address,
	id: remowt.subprocess.ProcId.Ty,
) {
	const sub = new remowt.subprocess.Service.Client(rpc.remote(agent));
	return await within(sub.wait_status({ id }), STEP);
}

async function exercise(rpc: Rpc<Address>, agent: Address) {
	const fs = new remowt.fs.Service.Client(rpc.remote(agent));
	const hosts = await within(
		fs.read_file_tiny({ path: 'C:\\Windows\\System32\\drivers\\etc\\hosts' }),
		STEP,
	);
	assert(hosts.kind === 'ok' && hosts.value.length > 0, hosts.kind);

	const [pipe, accept] = await within(rpc.remote(agent).pipe('stdout'), STEP);
	const echo = await spawned(
		rpc,
		agent,
		cmd('echo win-42', { kind: 'tunnel', value: pipe }),
		{ kind: 'detached' },
	);
	const stream = await within(accept.accept(), STEP);
	assertEquals(
		(await within(new Response(stream.readable).text(), STEP)).trimEnd(),
		'win-42',
	);
	await stream.writable.close().catch(() => {});
	assertEquals(await status(rpc, agent, echo), {
		kind: 'ok',
		value: { kind: 'code', value: 0 },
	});
	const seven = await spawned(rpc, agent, cmd('exit 7'), { kind: 'detached' });
	assertEquals(await status(rpc, agent, seven), {
		kind: 'ok',
		value: { kind: 'code', value: 7 },
	});
}

async function families(
	rpc: Rpc<Address>,
	agent: Address,
	linked: number,
	detached: number,
) {
	const family = (n: number) =>
		cmd(`start /b ping -n ${n} 127.0.0.1 >nul & ping -n ${n} 127.0.0.1 >nul`);
	await spawned(rpc, agent, family(linked), { kind: 'link' });
	await spawned(rpc, agent, family(detached), { kind: 'detached' });
	await sleep(2000);
	assertEquals(await pings(linked), 2);
	assertEquals(await pings(detached), 2);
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
			await families(rpc, agent, 607, 608);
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
