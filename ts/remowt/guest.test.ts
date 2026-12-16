import { assert, assertEquals, assertRejects } from '@std/assert';
import { type Duplex, Rpc, RpcError } from '@deltarocks/bifrostlink';
import { type Address, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import { connectHost, type HostLink, serveKeepalive } from './session.ts';
import { detachedSh, sh, sleep, within } from './testing.ts';

const RIG = Deno.env.get('REMOWT_GUEST_RIG');
const AGENT = Deno.env.get('REMOWT_GUEST_AGENT');
const VSOCK_PORT = 5000;
const BOOT = 60_000;
const HOST_SILENCE_MS = 15_000;

function cpioEntry(
	ino: number,
	name: string,
	mode: number,
	data: Uint8Array,
): Uint8Array[] {
	const hex = (n: number) => n.toString(16).padStart(8, '0');
	const header = '070701' +
		[ino, mode, 0, 0, 1, 0, data.length, 0, 0, 0, 0, name.length + 1, 0]
			.map(hex).join('');
	const head = new TextEncoder().encode(`${header}${name}\0`);
	const pad = (n: number) => new Uint8Array((4 - n % 4) % 4);
	return [head, pad(head.length), data, pad(data.length)];
}

async function initrd(dir: string): Promise<string> {
	const base = await Deno.readFile(`${RIG}/initrd`);
	const agent = await Deno.readFile(AGENT!);
	const parts = [
		base,
		new Uint8Array((4 - base.length % 4) % 4),
		...cpioEntry(1, 'remowt-agent', 0o100755, agent),
		...cpioEntry(2, 'TRAILER!!!', 0, new Uint8Array(0)),
	];
	const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
	let at = 0;
	for (const part of parts) {
		out.set(part, at);
		at += part.length;
	}
	const path = `${dir}/initrd`;
	await Deno.writeFile(path, out);
	return path;
}

async function boot(dir: string) {
	const serial = `${dir}/serial.sock`;
	const cid = 3 + (Deno.pid % 60000);
	const child = new Deno.Command('qemu-system-x86_64', {
		args: [
			'-enable-kvm',
			'-m',
			'256',
			'-nographic',
			'-no-reboot',
			'-kernel',
			`${RIG}/bzImage`,
			'-initrd',
			await initrd(dir),
			'-append',
			`console=ttyS0 panic=-1 quiet remowt.serial=org.remowt.agent remowt.vsock=${VSOCK_PORT}`,
			'-device',
			'virtio-serial-pci',
			'-chardev',
			`socket,id=agent,path=${serial},server=on,wait=off`,
			'-device',
			'virtserialport,chardev=agent,name=org.remowt.agent',
			'-device',
			`vhost-vsock-pci,guest-cid=${cid}`,
		],
		stdin: 'null',
		stdout: 'piped',
		stderr: 'inherit',
	}).spawn();
	let console = '';
	let markReady: () => void;
	const ready = new Promise<void>((resolve) => markReady = resolve);
	const pumped = child.stdout.pipeThrough(new TextDecoderStream()).pipeTo(
		new WritableStream({
			write(text) {
				console += text;
				if (console.includes('remowt-guest-rig ready')) {
					markReady();
				}
			},
		}),
	).catch(() => {});
	return {
		serial,
		cid,
		ready,
		console: () => console,
		async [Symbol.asyncDispose]() {
			child.kill('SIGKILL');
			await child.status;
			await pumped;
		},
	};
}

async function connectRetrying(
	connect: () => Promise<Duplex>,
): Promise<Duplex> {
	const deadline = Date.now() + BOOT;
	while (true) {
		try {
			return await connect();
		} catch (e) {
			if (Date.now() > deadline) {
				throw e;
			}
			await sleep(200);
		}
	}
}

function serialLink(rpc: Rpc<Address>, path: string): Promise<HostLink> {
	return connectRetrying(() => Deno.connect({ transport: 'unix', path }))
		.then((conn) => connectHost(rpc, conn));
}

function vsockLink(rpc: Rpc<Address>, cid: number): Promise<HostLink> {
	return connectRetrying(() =>
		Deno.connect({ transport: 'vsock', cid, port: VSOCK_PORT })
	).then((conn) => connectHost(rpc, conn));
}

async function read(
	rpc: Rpc<Address>,
	agent: Address,
	path: string,
): Promise<string | null> {
	const fs = new remowt.fs.Service.Client(rpc.remote(agent));
	try {
		return new TextDecoder().decode(
			await within(fs.read_file_tiny({ path })),
		);
	} catch (e) {
		if (e instanceof remowt.fs.NotFound.Error) {
			return null;
		}
		throw e;
	}
}

async function alive(rpc: Rpc<Address>, agent: Address, pid: number) {
	const stat = await read(rpc, agent, `/proc/${pid}/stat`);
	return stat !== null && !stat.split(')').pop()!.trim().startsWith('Z');
}

function sleeper(name: string): string {
	return `echo $$ > /tmp/${name}; exec sleep 600`;
}

async function spawnLinkedSleeper(
	rpc: Rpc<Address>,
	agent: Address,
	name: string,
): Promise<{ process: remowt.subprocess.Process.Client; pid: number }> {
	const linked = new remowt.subprocess.Linked.Client(rpc.remote(agent));
	const process = await within(linked.spawn({ spec: sh(sleeper(name)) }));
	return { process, pid: await pidOf(rpc, agent, name) };
}

async function spawnDetachedSleeper(
	rpc: Rpc<Address>,
	agent: Address,
	name: string,
): Promise<{ id: bigint; pid: number }> {
	const detached = new remowt.subprocess.Detached.Client(rpc.remote(agent));
	const id = await within(detached.spawn({ spec: detachedSh(sleeper(name)) }));
	return { id, pid: await pidOf(rpc, agent, name) };
}

async function pidOf(
	rpc: Rpc<Address>,
	agent: Address,
	name: string,
): Promise<number> {
	return await within((async () => {
		while (true) {
			const pid = Number((await read(rpc, agent, `/tmp/${name}`))?.trim());
			if (pid > 0) {
				return pid;
			}
			await sleep(50);
		}
	})());
}

async function exercise(rpc: Rpc<Address>, agent: Address) {
	const cmdline = await read(rpc, agent, '/proc/cmdline');
	assert(cmdline?.includes('remowt.serial=org.remowt.agent'), `${cmdline}`);
	const linked = new remowt.subprocess.Linked.Client(rpc.remote(agent));
	const [pipe, accept] = await within(rpc.remote(agent).pipe('stdout'));
	using process = await within(
		linked.spawn({
			spec: sh('echo vm-$((40+2)); exit 7', { kind: 'tunnel', value: pipe }),
		}),
	);
	const stream = await within(accept.accept());
	assertEquals(await within(new Response(stream.readable).text()), 'vm-42\n');
	await stream.writable.close().catch(() => {});
	assertEquals(await within(process.wait()), {
		kind: 'code',
		value: 7,
	});
}

Deno.test({
	name: 'the agent in a VM serves a Deno host over virtio-serial and vsock',
	ignore: RIG === undefined || AGENT === undefined,
	async fn() {
		const dir = await Deno.makeTempDir();
		const rpc = new Rpc<Address>(USER, rpcOptions);
		serveKeepalive(rpc);
		try {
			await using vm = await boot(dir);
			await within(vm.ready, BOOT).catch((e) => {
				throw new Error(`${e.message}; console:\n${vm.console()}`);
			});
			await sleep(2000);

			let serial = await serialLink(rpc, vm.serial);
			const first = await within(serial.connected(), BOOT);
			await exercise(rpc, first);
			const linked = await spawnLinkedSleeper(rpc, first, 'linked');
			const detached = await spawnDetachedSleeper(rpc, first, 'detached');
			await sleep(HOST_SILENCE_MS + 5000);
			assert(
				await alive(rpc, first, linked.pid),
				'an idle Deno host lost its serial session',
			);

			await serial[Symbol.asyncDispose]();
			await sleep(2000);
			serial = await serialLink(rpc, vm.serial);
			assertEquals(await within(serial.connected(), BOOT), first);
			await exercise(rpc, first);
			assert(
				!(await alive(rpc, first, linked.pid)),
				'a link child outlived its session',
			);
			assert(
				await alive(rpc, first, detached.pid),
				'a detached child died with the session',
			);
			const detachedClient = new remowt.subprocess.Detached.Client(
				rpc.remote(first),
			);
			const listed = await within(detachedClient.list());
			assert(
				listed.some((p) =>
					p.id === detached.id && p.pid === detached.pid && p.status === null
				),
				'the detached child is not listed after the reconnect',
			);
			await assertRejects(
				() => within(linked.process.wait()),
				RpcError,
			);
			linked.process.dispose();

			await within(
				detachedClient.spawn({ spec: detachedSh('kill -9 $PPID') }),
			).catch(() => {});
			const restarted = (await within(
				serial.waitFor((a) =>
					a !== null && 'conn' in a && 'conn' in first && a.conn !== first.conn
				),
				BOOT,
			))!;
			await exercise(rpc, restarted);
			await serial[Symbol.asyncDispose]();

			let vsock = await vsockLink(rpc, vm.cid);
			const overVsock = await within(vsock.connected(), BOOT);
			await exercise(rpc, overVsock);
			await vsock[Symbol.asyncDispose]();
			vsock = await vsockLink(rpc, vm.cid);
			assertEquals(await within(vsock.connected(), BOOT), overVsock);
			await exercise(rpc, overVsock);
			await vsock[Symbol.asyncDispose]();
		} finally {
			rpc.close();
			await Deno.remove(dir, { recursive: true });
		}
	},
});
