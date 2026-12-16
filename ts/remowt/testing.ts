import type { remowt } from './generated/mod.ts';

export const WAIT = 20_000;

export function within<T>(promise: Promise<T>, ms = WAIT): Promise<T> {
	let timer: ReturnType<typeof setTimeout>;
	return Promise.race([
		promise,
		new Promise<never>((_, reject) => {
			timer = setTimeout(
				() => reject(new Error(`timed out after ${ms} ms`)),
				ms,
			);
		}),
	]).finally(() => clearTimeout(timer));
}

export function sleep(ms: number): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, ms));
}

export function sh(
	script: string,
	stdout: remowt.subprocess.StdioSpec.Ty = { kind: 'null' },
): remowt.subprocess.SpawnSpec.Ty {
	return {
		program: 'sh',
		args: ['-c', script],
		env: [],
		env_clear: false,
		cwd: null,
		stdin: { kind: 'null' },
		stdout,
		stderr: { kind: 'null' },
	};
}

export function detachedSh(
	script: string,
	stdout: remowt.subprocess.DetachedOutput.Ty = { kind: 'null' },
): remowt.subprocess.DetachedSpec.Ty {
	return {
		program: 'sh',
		args: ['-c', script],
		env: [],
		env_clear: false,
		cwd: null,
		stdout,
		stderr: { kind: 'null' },
	};
}
