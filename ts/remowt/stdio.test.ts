import { assertEquals, assertRejects, assertStringIncludes } from '@std/assert';
import { lengthPrefixed, Rpc } from '@deltarocks/bifrostlink';
import { type Address, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import { sh } from './testing.ts';

const AGENT = Deno.env.get('REMOWT_TEST_AGENT') ??
	new URL('../../../target/debug/remowt-agent', import.meta.url).pathname;

type Spec = remowt.subprocess.SpawnSpec.Ty;

function overStdio(binary = AGENT) {
	const conn = crypto.randomUUID();
	const child = new Deno.Command(binary, {
		args: ['real-agent', '--local', '--id', conn],
		stdin: 'piped',
		stdout: 'piped',
		stderr: 'inherit',
	}).spawn();
	const rpc = new Rpc<Address>(USER, rpcOptions);
	const agent: Address = { kind: 'agent', conn };
	rpc.addDirect(
		agent,
		lengthPrefixed({ readable: child.stdout, writable: child.stdin }),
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
	await using link = overStdio();
	const path = await Deno.makeTempFile();
	try {
		await Deno.writeTextFile(path, 'remowt from deno');
		const fs = new remowt.fs.Service.Client(link.rpc.remote(link.agent));
		const read = await fs.read_file_tiny({ path });
		assertEquals(read.kind, 'ok');
		assertEquals(
			new TextDecoder().decode(read.kind === 'ok' ? read.value : undefined),
			'remowt from deno',
		);
	} finally {
		await Deno.remove(path);
	}
});

Deno.test('an exit code and a signal are reported', async () => {
	await using link = overStdio();
	const sub = new remowt.subprocess.Service.Client(
		link.rpc.remote(link.agent),
	);
	const status = async (
		spec: Spec,
		lifetime: remowt.subprocess.Lifetime.Ty,
	) => {
		const spawned = await sub.spawn_with({ spec, lifetime });
		if (spawned.kind !== 'ok') {
			throw new Error(`spawn failed: ${JSON.stringify(spawned)}`);
		}
		return await sub.wait_status({ id: spawned.value });
	};
	assertEquals(await status(sh('exit 3'), { kind: 'detached' }), {
		kind: 'ok',
		value: { kind: 'code', value: 3 },
	});
	assertEquals(await status(sh('kill -9 $$'), { kind: 'link' }), {
		kind: 'ok',
		value: { kind: 'signal', value: 9 },
	});
});

Deno.test('stdout comes through a pipe', async () => {
	await using link = overStdio();
	const sub = new remowt.subprocess.Service.Client(
		link.rpc.remote(link.agent),
	);
	const [pipe, accept] = await link.rpc.remote(link.agent).pipe('stdout');
	const spawned = await sub.spawn_with({
		spec: sh('echo deno-42', { kind: 'tunnel', value: pipe }),
		lifetime: { kind: 'detached' },
	});
	if (spawned.kind !== 'ok') {
		throw new Error(`spawn failed: ${JSON.stringify(spawned)}`);
	}
	const stream = await accept.accept();
	const out = await new Response(stream.readable).text();
	await stream.writable.close().catch(() => {});
	assertEquals(out, 'deno-42\n');
	assertEquals(await sub.wait_status({ id: spawned.value }), {
		kind: 'ok',
		value: { kind: 'code', value: 0 },
	});
});

Deno.test('an agent without a share answers map_share with no_share', async () => {
	await using link = overStdio();
	const guest = new remowt.guest.Service.Client(link.rpc.remote(link.agent));
	assertEquals(await guest.map_share({ secret: 'hunter2' }), {
		kind: 'err',
		value: { kind: 'no_share' },
	});
});

Deno.test({
	name: 'an old agent answers map_share with an error',
	ignore: Deno.env.get('REMOWT_OLD_AGENT') === undefined,
	async fn() {
		await using link = overStdio(Deno.env.get('REMOWT_OLD_AGENT'));
		const guest = new remowt.guest.Service.Client(link.rpc.remote(link.agent));
		const error = await assertRejects(() =>
			guest.map_share({ secret: 'hunter2' })
		);
		assertStringIncludes(String(error), 'no handler defined');
	},
});
