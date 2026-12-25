let teardown: Promise<void> = Promise.resolve();

export function waitReplicaTeardown(): Promise<void> {
  return teardown;
}

export function setReplicaTeardown(next: Promise<void>): void {
  teardown = Promise.all([teardown, next]).then(() => undefined).catch(() => undefined);
}
