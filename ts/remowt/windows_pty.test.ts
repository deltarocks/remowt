import { assert, assertEquals, assertMatch } from '@std/assert';
import { Rpc } from '@deltarocks/bifrostlink';
import { type Address, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import { connectHost, type HostLink, serveKeepalive } from './session.ts';
import { sleep, within } from './testing.ts';

const SCRIPT = Deno.env.get('SBX_WIN_VM');
const DIR = Deno.env.get('SBX_WIN_VM_DIR');
const SERIAL = Deno.env.get('SBX_WIN_VM_SERIAL');
const AGENT_EXE = Deno.env.get('REMOWT_WINDOWS_AGENT');
const AGENT = 'C:\\sbx\\remowt-agent.exe';
const STEP = 60_000;
const MARK = 'wk64-pty';
const CLEAN_UP =
	"Get-CimInstance Win32_Process | Where-Object { ($_.ExecutablePath -eq 'C:\\sbx\\remowt-agent.exe') -or ($_.Name -eq 'PING.EXE' -and $_.CommandLine -match '-n 62[0-9] ') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";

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
	if (AGENT_EXE !== undefined) {
		const copied = await vm(['scp-to', 'C:/sbx/', AGENT_EXE]);
		assert(copied.success, `copying ${AGENT_EXE}`);
	}
}

async function pings(count: number): Promise<number> {
	const counted = await run(
		`@(Get-CimInstance Win32_Process -Filter "Name='PING.EXE'" | Where-Object { $_.CommandLine -like '*-n ${count} *' }).Count`,
	);
	return Number(counted.trim());
}

async function shellOwner(): Promise<string> {
	return (await run(
		`Get-CimInstance Win32_Process -Filter "Name='cmd.exe'" | Where-Object { $_.CommandLine -match 'title ${MARK}' } | ForEach-Object { $o = Invoke-CimMethod -InputObject $_ -MethodName GetOwner; "$($_.SessionId) $($o.Domain)\\$($o.User)" }`,
	)).trim();
}

const ESC = String.fromCharCode(0x1b);
const BEL = String.fromCharCode(0x07);
const ESCAPES = new RegExp(
	`${ESC}\\[[0-9;?<=>]*[ -/]*[@-~]|${ESC}\\][^${BEL}${ESC}]*(?:${BEL}|${ESC}\\\\)|${ESC}[()][0-9A-Za-z]|${ESC}[=>78]`,
	'g',
);

class Terminal {
	text = '';
	readonly #writer: WritableStreamDefaultWriter<Uint8Array>;
	readonly ended: Promise<void>;

	constructor(stream: {
		readable: ReadableStream<Uint8Array>;
		writable: WritableStream<Uint8Array>;
	}) {
		this.#writer = stream.writable.getWriter();
		this.ended = (async () => {
			const decoder = new TextDecoder();
			for await (const chunk of stream.readable) {
				this.text += decoder.decode(chunk, { stream: true });
			}
		})();
		this.ended.catch(() => {});
	}

	get plain(): string {
		return this.text.replace(ESCAPES, '');
	}

	mark(): number {
		return this.plain.length;
	}

	async type(line: string) {
		await this.#writer.write(new TextEncoder().encode(`${line}\r`));
	}

	async waitFor(pattern: RegExp, from = 0): Promise<RegExpMatchArray> {
		const deadline = Date.now() + STEP;
		for (;;) {
			const found = this.plain.slice(from).match(pattern);
			if (found !== null) {
				return found;
			}
			if (Date.now() > deadline) {
				throw new Error(
					`${pattern} did not appear; the terminal shows:\n${
						this.plain.slice(from)
					}`,
				);
			}
			await sleep(100);
		}
	}

	async close() {
		await this.#writer.close().catch(() => {});
	}
}

async function opened(
	rpc: Rpc<Address>,
	agent: Address,
	request: (
		pty: remowt.pty.Service.Client<Address>,
		tunnel: remowt.pty.Service.open_shell_with.Request.Ty['tunnel'],
	) => Promise<remowt.pty.Service.open_shell_with.Response.Ty>,
): Promise<{ id: bigint; terminal: Terminal }> {
	const remote = rpc.remote(agent);
	const pty = new remowt.pty.Service.Client(remote);
	const [pipe, accept] = await within(remote.pipe('shell'), STEP);
	const result = await within(request(pty, pipe), STEP);
	if (result.kind !== 'ok') {
		throw new Error(
			`opening the shell failed: ${JSON.stringify(result.value)}`,
		);
	}
	return {
		id: result.value,
		terminal: new Terminal(await within(accept.accept(), STEP)),
	};
}

function spec(
	cols: number,
	rows: number,
): remowt.pty.ShellSpec.Ty {
	return {
		program: 'cmd.exe',
		args: ['/k', `title ${MARK}`],
		env: [{ key: 'GREETING', value: 'hello-wk64' }],
		cwd: 'C:\\Windows\\Temp',
		term: 'xterm-256color',
		cols,
		rows,
	};
}

async function exerciseShells(
	rpc: Rpc<Address>,
	agent: Address,
	owner: RegExp,
	home: RegExp,
) {
	const pty = new remowt.pty.Service.Client(rpc.remote(agent));
	const { id, terminal } = await opened(
		rpc,
		agent,
		(pty, tunnel) => pty.open_shell_with({ tunnel, spec: spec(120, 30) }),
	);
	await terminal.type('echo mark-%GREETING%-%CD%-%TERM%');
	await terminal.waitFor(/mark-hello-wk64-C:\\Windows\\Temp-xterm-256color/);
	assertMatch(await shellOwner(), owner);

	let from = terminal.mark();
	await terminal.type('mode con');
	await terminal.waitFor(/Lines:\s*30\s*Columns:\s*120/, from);
	const resized = await within(pty.resize({ id, cols: 100, rows: 40 }), STEP);
	assertEquals(resized.kind, 'ok', JSON.stringify(resized));
	from = terminal.mark();
	await terminal.type('mode con');
	await terminal.waitFor(/Lines:\s*40\s*Columns:\s*100/, from);

	await terminal.type('exit 5');
	await within(terminal.ended, STEP);
	assertEquals(await within(pty.wait_shell({ id }), STEP), {
		kind: 'ok',
		value: { kind: 'code', value: 5 },
	});
	const after = await within(pty.resize({ id, cols: 80, rows: 24 }), STEP);
	assertEquals(after, { kind: 'err', value: { kind: 'no_such_shell' } });

	const tree = await opened(
		rpc,
		agent,
		(pty, tunnel) => pty.open_shell_with({ tunnel, spec: spec(120, 30) }),
	);
	await tree.terminal.type('start /b ping -n 621 127.0.0.1 >nul');
	await tree.terminal.type('ping -n 622 127.0.0.1 >nul');
	const started = Date.now();
	while (await pings(621) !== 1 || await pings(622) !== 1) {
		assert(Date.now() - started < STEP, 'the pings did not start');
		await sleep(500);
	}
	await tree.terminal.close();
	const left = Date.now();
	while (await pings(621) !== 0 || await pings(622) !== 0) {
		assert(
			Date.now() - left < 20_000,
			'the shell and its children outlived the client',
		);
		await sleep(500);
	}
	console.log(
		`the shell's tree was gone ${Date.now() - left} ms after its client`,
	);
	await within(tree.terminal.ended, STEP);
	assertEquals(await within(pty.wait_shell({ id: tree.id }), STEP), {
		kind: 'ok',
		value: { kind: 'code', value: 1 },
	});

	const plain = await opened(
		rpc,
		agent,
		(pty, tunnel) =>
			pty.open_shell({ tunnel, term: 'xterm-256color', cols: 120, rows: 30 }),
	);
	await plain.terminal.type('echo home-%CD%');
	await plain.terminal.waitFor(home);
	await plain.terminal.type('exit');
	await within(plain.terminal.ended, STEP);
}

async function session(link: HostLink): Promise<Address> {
	return await within(link.connected(), STEP);
}

const ignore = SCRIPT === undefined || DIR === undefined ||
	SERIAL === undefined;

Deno.test({
	name: 'a ConPTY shell from an agent in session 0 over virtio-serial',
	ignore,
	async fn() {
		await prepare();
		const rpc = new Rpc<Address>(USER, rpcOptions);
		serveKeepalive(rpc);
		try {
			const started = await run(
				`(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = 'cmd /c ${AGENT} real-agent --local --serial org.remowt.agent 2> C:\\Windows\\Temp\\remowt-wk64-pty.log' }).ReturnValue`,
			);
			assertEquals(started.trim(), '0', 'starting the agent');
			const link = connectHost(
				rpc,
				await Deno.connect({ transport: 'unix', path: SERIAL! }),
			);
			try {
				const agent = await session(link);
				const user = (await run('whoami')).trim().replaceAll('\\', '\\\\');
				await exerciseShells(
					rpc,
					agent,
					new RegExp(`^0 ${user}$`, 'i'),
					/home-C:\\Users\\[^\\\r\n]+/i,
				);
			} finally {
				await link[Symbol.asyncDispose]();
			}
		} finally {
			rpc.close();
			await run(CLEAN_UP);
		}
	},
});

Deno.test({
	name: 'a ConPTY shell from the service as LocalSystem in session 0',
	ignore,
	async fn() {
		await prepare();
		const rpc = new Rpc<Address>(USER, rpcOptions);
		serveKeepalive(rpc);
		const installed = await run(
			`& '${AGENT}' service install --serial org.remowt.agent --log C:\\Windows\\Temp\\remowt-wk64-service.log 2>&1 | Out-String; "exit $LASTEXITCODE"`,
		);
		assertMatch(installed, /exit 0/, installed);
		try {
			const link = connectHost(
				rpc,
				await Deno.connect({ transport: 'unix', path: SERIAL! }),
			);
			try {
				const agent = await session(link);
				await exerciseShells(
					rpc,
					agent,
					/^0 NT AUTHORITY\\SYSTEM$/i,
					/home-C:\\Windows\\system32\\config\\systemprofile/i,
				);
			} finally {
				await link[Symbol.asyncDispose]();
			}
		} finally {
			rpc.close();
			const removed = await run(
				`& '${AGENT}' service uninstall 2>&1 | Out-String`,
			);
			console.log(removed.trim());
			await run(CLEAN_UP);
		}
	},
});
