import { assert, assertEquals, assertRejects } from '@std/assert';
import { lengthPrefixed, Rpc } from '@deltarocks/bifrostlink';
import { Input } from '@deltarocks/bifrostlink/pds';
import { connect, TRUSTED } from '@deltarocks/bifrostlink/hello';
import { type Address, addressCodec, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import { detachedSh, sh, sleep } from './testing.ts';

const AGENT = Deno.env.get('REMOWT_TEST_AGENT') ??
	new URL('../../target/debug/remowt-agent', import.meta.url).pathname;

async function windowVersions(): Promise<remowt.window.Versions.Ty> {
	const source = await Deno.readTextFile(
		new URL(
			'../../crates/remowt-link-shared/src/window.rs',
			import.meta.url,
		),
	);
	const found =
		/const VERSIONS: Versions = Versions \{\s*oldest: (\d+),\s*newest: (\d+),\s*\}/
			.exec(source);
	assert(found !== null, 'window.rs has no VERSIONS');
	return { oldest: Number(found[1]), newest: Number(found[2]) };
}

async function running(
	fs: remowt.fs.Service.Client<Address>,
	pid: number,
): Promise<boolean> {
	try {
		const stat = new TextDecoder().decode(
			await fs.read_file_tiny({ path: `/proc/${pid}/stat` }),
		);
		return !stat.split(')').pop()!.trim().startsWith('Z');
	} catch (e) {
		if (
			e instanceof remowt.fs.NotFound.Error ||
			e instanceof remowt.fs.Unknown.Error
		) {
			return false;
		}
		throw e;
	}
}

async function gone(
	fs: remowt.fs.Service.Client<Address>,
	pid: number,
): Promise<boolean> {
	for (let i = 0; i < 200; i++) {
		if (!(await running(fs, pid))) {
			return true;
		}
		await sleep(25);
	}
	return false;
}

async function pidIn(path: string): Promise<number> {
	for (let i = 0; i < 400; i++) {
		const pid = Number((await Deno.readTextFile(path).catch(() => '')).trim());
		if (pid > 0) {
			return pid;
		}
		await sleep(25);
	}
	throw new Error(`no pid in ${path}`);
}

async function overStdio(env: Record<string, string> = {}) {
	const conn = crypto.randomUUID();
	const child = new Deno.Command(AGENT, {
		args: ['real-agent', '--local', '--id', conn],
		env,
		stdin: 'piped',
		stdout: 'piped',
		stderr: 'inherit',
	}).spawn();
	const rpc = new Rpc<Address>(USER, rpcOptions);
	const agent: Address = { kind: 'agent', conn };
	rpc.addLink(
		await connect(
			lengthPrefixed({ readable: child.stdout, writable: child.stdin }),
			{ codec: addressCodec, methods: [TRUSTED], me: USER },
		),
	);
	return {
		rpc,
		agent,
		async [Symbol.asyncDispose]() {
			rpc.close();
			await child.status;
		},
	};
}

Deno.test('a file is read over stdio', async () => {
	await using link = await overStdio();
	const path = await Deno.makeTempFile();
	try {
		await Deno.writeTextFile(path, 'remowt from deno');
		const fs = new remowt.fs.Service.Client(link.rpc.remote(link.agent));
		const read = await fs.read_file_tiny({ path });
		assertEquals(new TextDecoder().decode(read), 'remowt from deno');
	} finally {
		await Deno.remove(path);
	}
});

Deno.test('an exit code and a signal are reported', async () => {
	await using link = await overStdio();
	const linked = new remowt.subprocess.Linked.Client(
		link.rpc.remote(link.agent),
	);
	using three = await linked.spawn({ spec: sh('exit 3') });
	assertEquals(await three.wait(), { kind: 'code', value: 3 });
	using killed = await linked.spawn({ spec: sh('kill -9 $$') });
	assertEquals(await killed.wait(), { kind: 'signal', value: 9 });

	const detached = new remowt.subprocess.Detached.Client(
		link.rpc.remote(link.agent),
	);
	const id = await detached.spawn({ spec: detachedSh('exit 4') });
	assertEquals(await detached.wait({ id }), { kind: 'code', value: 4 });
	assertEquals(await detached.status({ id }), { kind: 'code', value: 4 });
	await assertRejects(
		() => detached.wait({ id: id + 1n }),
		remowt.subprocess.NoSuchProcess.Error,
	);
});

Deno.test('a released linked process is killed and a detached one is not', async () => {
	await using link = await overStdio();
	const dir = await Deno.makeTempDir();
	try {
		const remote = link.rpc.remote(link.agent);
		const linked = new remowt.subprocess.Linked.Client(remote);
		const detached = new remowt.subprocess.Detached.Client(remote);
		const fs = new remowt.fs.Service.Client(remote);
		const sleeper = (name: string) =>
			`echo $$ > ${dir}/${name}; exec sleep 600`;
		const released = await linked.spawn({ spec: sh(sleeper('linked')) });
		const id = await detached.spawn({ spec: detachedSh(sleeper('detached')) });
		const linkedPid = await pidIn(`${dir}/linked`);
		const detachedPid = await pidIn(`${dir}/detached`);
		released.dispose();
		assert(await gone(fs, linkedPid), 'the released process survived');
		assert(await running(fs, detachedPid), 'the detached process died');
		const listed = await detached.list();
		assert(
			listed.some((p) =>
				p.id === id && p.pid === detachedPid && p.status === null
			),
			JSON.stringify(listed, (_k, v) => typeof v === 'bigint' ? String(v) : v),
		);
		await detached.kill({ id, signal: 9 });
		assertEquals(await detached.wait({ id }), { kind: 'signal', value: 9 });
	} finally {
		await Deno.remove(dir, { recursive: true });
	}
});

Deno.test('stdout comes through a pipe', async () => {
	await using link = await overStdio();
	const linked = new remowt.subprocess.Linked.Client(
		link.rpc.remote(link.agent),
	);
	const [pipe, accept] = await link.rpc.remote(link.agent).pipe('stdout');
	using echo = await linked.spawn({
		spec: sh('echo deno-42', { kind: 'tunnel', value: pipe }),
	});
	const stream = await accept.accept();
	const out = await new Response(stream.readable).text();
	await stream.writable.close().catch(() => {});
	assertEquals(out, 'deno-42\n');
	assertEquals(await echo.wait(), { kind: 'code', value: 0 });
});

Deno.test('an agent without a share answers map_share with no_share', async () => {
	await using link = await overStdio();
	const guest = new remowt.guest.Service.Client(link.rpc.remote(link.agent));
	await assertRejects(
		() => guest.map_share({ secret: 'hunter2' }),
		remowt.guest.NoShare.Error,
	);
});

Deno.test('a shell runs its program in its directory with its environment', async () => {
	await using link = await overStdio();
	const dir = await Deno.makeTempDir();
	try {
		const remote = link.rpc.remote(link.agent);
		const pty = new remowt.pty.Service.Client(remote);
		const [pipe, accept] = await remote.pipe('shell');
		using _shell = await pty.open_shell_with({
			tunnel: pipe,
			spec: {
				program: 'sh',
				args: [
					'-c',
					'pwd -P; echo "greeting=$GREETING"; echo "term=$TERM"; stty size',
				],
				env: [{ key: 'GREETING', value: 'hello from deno' }],
				env_clear: false,
				cwd: dir,
				term: 'xterm-test',
				cols: 100,
				rows: 30,
			},
		});
		const stream = await accept.accept();
		const out = (await new Response(stream.readable).text()).replaceAll(
			'\r\n',
			'\n',
		);
		await stream.writable.close().catch(() => {});
		assertEquals(out.split('\n'), [
			await Deno.realPath(dir),
			'greeting=hello from deno',
			'term=xterm-test',
			'30 100',
			'',
		]);
	} finally {
		await Deno.remove(dir, { recursive: true });
	}
});

Deno.test('a shell reports how it exited', async () => {
	await using link = await overStdio();
	const remote = link.rpc.remote(link.agent);
	const pty = new remowt.pty.Service.Client(remote);
	const [pipe, accept] = await remote.pipe('shell');
	using shell = await pty.open_shell_with({
		tunnel: pipe,
		spec: {
			program: 'sh',
			args: ['-c', 'exit 6'],
			env: [],
			env_clear: false,
			cwd: null,
			term: 'xterm-256color',
			cols: 80,
			rows: 24,
		},
	});
	const stream = await accept.accept();
	await new Response(stream.readable).arrayBuffer();
	await stream.writable.close().catch(() => {});
	assertEquals(await shell.wait(), { kind: 'code', value: 6 });
});

async function openWrite(
	remote: ReturnType<Rpc<Address>['remote']>,
	spec: remowt.fs.WriteSpec.Ty,
) {
	const fs = new remowt.fs.Service.Client(remote);
	const [pipe, accept] = await remote.readPipe('write');
	const write = await fs.write_file({ spec, data: pipe });
	const writable = await accept.accept();
	return { write, writer: writable.getWriter() };
}

async function temps(dir: string): Promise<string[]> {
	const names = [];
	for await (const entry of Deno.readDir(dir)) {
		if (entry.name.startsWith('.') && entry.name.endsWith('.tmp')) {
			names.push(entry.name);
		}
	}
	return names;
}

Deno.test('a file is written whole with its mode', async () => {
	await using link = await overStdio();
	const dir = await Deno.makeTempDir();
	try {
		const path = `${dir}/secrets/one.json`;
		const data = new TextEncoder().encode('{"a":1}');
		const { write, writer } = await openWrite(link.rpc.remote(link.agent), {
			path,
			mode: 0o600,
			parents: 0o700,
		});
		using _write = write;
		await writer.write(data);
		await writer.close();
		await write.finish({ len: BigInt(data.length) });
		assertEquals(await Deno.readFile(path), data);
		assertEquals((await Deno.stat(path)).mode! & 0o777, 0o600);
		assertEquals((await Deno.stat(`${dir}/secrets`)).mode! & 0o777, 0o700);
		assertEquals(await temps(`${dir}/secrets`), []);
	} finally {
		await Deno.remove(dir, { recursive: true });
	}
});

Deno.test('a released or short write leaves the target as it was', async () => {
	await using link = await overStdio();
	const dir = await Deno.makeTempDir();
	try {
		const path = `${dir}/secret`;
		await Deno.writeTextFile(path, 'old');
		const remote = link.rpc.remote(link.agent);

		const released = await openWrite(remote, {
			path,
			mode: 0o600,
			parents: null,
		});
		await released.writer.write(new TextEncoder().encode('new'));
		await released.writer.close();
		released.write.dispose();
		for (let i = 0; (await temps(dir)).length > 0; i++) {
			assert(i < 400, 'the released write left its temporary file');
			await sleep(25);
		}
		assertEquals(await Deno.readTextFile(path), 'old');

		const short = await openWrite(remote, { path, mode: 0o600, parents: null });
		using _short = short.write;
		await short.writer.write(new TextEncoder().encode('ne'));
		await short.writer.close();
		await assertRejects(
			() => short.write.finish({ len: 3n }),
			remowt.fs.WriteFailed.Error,
		);
		assertEquals(await Deno.readTextFile(path), 'old');
		assertEquals(await temps(dir), []);
	} finally {
		await Deno.remove(dir, { recursive: true });
	}
});

Deno.test({
	name: 'a compositor session outlives its agent and has two viewers',
	ignore: Deno.build.os !== 'linux',
	async fn() {
		const runtime = await Deno.makeTempDir();
		const env = { XDG_RUNTIME_DIR: runtime };
		const spec: remowt.compositor.SessionSpec.Ty = {
			name: 'WK-101',
			mode: { kind: 'vnc' },
			size: { width: 640, height: 480 },
			keyboard: {
				rules: null,
				model: null,
				layout: 'us',
				variant: null,
				options: null,
			},
			gpu: { kind: 'none' },
		};
		try {
			let session: remowt.compositor.Session.Ty;
			{
				await using link = await overStdio(env);
				const compositor = new remowt.compositor.Service.Client(
					link.rpc.remote(link.agent),
				);
				session = await compositor.ensure({ spec });
				assertEquals(session.spec, spec);
				assertEquals(
					session.env.find((v) => v.key === 'WAYLAND_DISPLAY')?.value,
					session.display,
				);
				assertEquals(await compositor.ensure({ spec }), session);
			}

			await using link = await overStdio(env);
			const remote = link.rpc.remote(link.agent);
			const compositor = new remowt.compositor.Service.Client(remote);
			assertEquals(await compositor.list(), [session]);

			const viewers = [];
			for (const label of ['first', 'second']) {
				const [tunnel, accept] = await remote.pipe(label);
				await compositor.attach({ name: spec.name, tunnel });
				viewers.push(await accept.accept());
			}
			for (const { readable } of viewers) {
				const reader = readable.getReader();
				const { value } = await reader.read();
				assertEquals(new TextDecoder().decode(value), 'RFB 003.008\n');
				reader.releaseLock();
			}
			for (const { readable, writable } of viewers) {
				await writable.close();
				await readable.cancel();
			}

			await compositor.stop({ name: spec.name });
			assertEquals(await compositor.status({ name: spec.name }), null);
			const [tunnel] = await remote.pipe('late');
			await assertRejects(
				() => compositor.attach({ name: spec.name, tunnel }),
				remowt.compositor.NotRunning.Error,
			);
		} finally {
			await using link = await overStdio(env);
			await new remowt.compositor.Service.Client(link.rpc.remote(link.agent))
				.stop({ name: spec.name });
			await Deno.remove(runtime, { recursive: true });
		}
	},
});

Deno.test({
	name: 'a session of windows greets its viewers',
	ignore: Deno.build.os !== 'linux',
	async fn() {
		const runtime = await Deno.makeTempDir();
		try {
			await using link = await overStdio({ XDG_RUNTIME_DIR: runtime });
			const remote = link.rpc.remote(link.agent);
			const compositor = new remowt.compositor.Service.Client(remote);
			const name = 'windows';
			await compositor.ensure({
				spec: {
					name,
					mode: { kind: 'windows' },
					size: { width: 640, height: 480 },
					keyboard: {
						rules: null,
						model: null,
						layout: null,
						variant: null,
						options: null,
					},
					gpu: { kind: 'none' },
				},
			});
			try {
				for (const kind of ['lead', 'watch'] as const) {
					const [tunnel, accept] = await remote.pipe(kind);
					await compositor.attach_windows({ name, role: { kind }, tunnel });
					const port = lengthPrefixed(await accept.accept());
					const reader = port.readable.getReader();
					const { value } = await reader.read();
					const hello = remowt.window.Event.deserialize(new Input(value!));
					assertEquals(hello, {
						kind: 'hello',
						value: await windowVersions(),
					});
					await port.writable.close();
					await reader.cancel();
				}
			} finally {
				await compositor.stop({ name });
			}
		} finally {
			await Deno.remove(runtime, { recursive: true });
		}
	},
});

Deno.test({
	name: 'a shell session goes on with the next agent and restores what it kept',
	ignore: Deno.build.os !== 'linux',
	async fn() {
		const runtime = await Deno.makeTempDir();
		const env = { XDG_RUNTIME_DIR: runtime };
		const name = 'one';
		const decoder = new TextDecoder();
		const client = (link: Awaited<ReturnType<typeof overStdio>>) =>
			new remowt.shell_session.Service.Client(link.rpc.remote(link.agent));
		const attach = async (link: Awaited<ReturnType<typeof overStdio>>) => {
			const [tunnel, accept] = await link.rpc.remote(link.agent).pipe('shell');
			const attached = await client(link).attach({ name, tunnel });
			return { attached, stream: await accept.accept() };
		};
		const read = async (
			{ readable }: { readable: ReadableStream<Uint8Array> },
			until: string,
		) => {
			const reader = readable.getReader();
			let text = '';
			while (!text.includes(until)) {
				const { value, done } = await reader.read();
				if (done) throw new Error(`ended after ${text}`);
				text += decoder.decode(value, { stream: true });
			}
			reader.releaseLock();
			return text;
		};
		try {
			{
				await using link = await overStdio(env);
				await client(link).start({
					spec: {
						name,
						label: '',
						shell: {
							program: 'sh',
							args: ['-c', 'stty -echo; printf ready; read x; echo "got $x"'],
							env: [],
							env_clear: false,
							cwd: null,
							term: 'xterm',
							cols: 80,
							rows: 24,
						},
					},
				});
				const { attached, stream } = await attach(link);
				assertEquals(await read(stream, 'ready'), 'ready');
				const size = {
					at: (await attached.replay()).start,
					cols: 80,
					rows: 24,
				};
				await attached.keep({
					screen: { size, data: new TextEncoder().encode('screen') },
				});
				assertEquals((await attached.foreground()).program, 'sh');
				await stream.writable.close().catch(() => {});
				await stream.readable.cancel().catch(() => {});
				attached.dispose();
			}
			await using link = await overStdio(env);
			assertEquals(
				(await client(link).list()).map((s) => [s.name, s.attachable]),
				[[name, true]],
			);
			const { attached, stream } = await attach(link);
			const replay = await attached.replay();
			assertEquals(decoder.decode(replay.screen!.data), 'screen');
			assertEquals(replay.sizes.map(({ cols, rows }) => [cols, rows]), [[
				80,
				24,
			]]);
			const writer = stream.writable.getWriter();
			await writer.write(new TextEncoder().encode('it\n'));
			assertEquals(
				(await read(stream, 'got it')).replaceAll('\r', '').trim(),
				'readygot it',
			);
			assertEquals(await attached.wait(), { kind: 'code', value: 0 });
			await writer.close().catch(() => {});
			await stream.readable.cancel().catch(() => {});
			attached.dispose();
		} finally {
			await Deno.remove(runtime, { recursive: true });
		}
	},
});
