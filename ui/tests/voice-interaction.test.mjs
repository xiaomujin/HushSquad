import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MockBackend } from '../src/lib/ipc.ts';

async function connect(backend, mode) {
  await backend.connect({
    addr: '127.0.0.1:64738',
    identity: { kind: 'anonymous' },
    trust: { kind: 'remember', fingerprint: 'dev' },
    voice: { mode, threshold_db: -38, preroll_frames: 3 },
  });
}

function observe(backend) {
  const observed = { phase: 'disconnected', meters: null, firstResumedTx: undefined };
  let awaitResumedMeters = false;
  backend.subscribe({
    onPhase: (phase) => {
      if (phase === 'in_channel' && observed.phase === 'reconnecting') awaitResumedMeters = true;
      observed.phase = phase;
    },
    onMeters: (meters) => {
      observed.meters = meters;
      if (awaitResumedMeters) {
        observed.firstResumedTx = meters.tx;
        awaitResumedMeters = false;
      }
    },
    onChannels() {},
    onAudio() {},
    onMembers() {},
    onNet() {},
    onPerms() {},
  });
  return observed;
}

async function emitMeters() {
  await new Promise((resolve) => setTimeout(resolve, 60));
}

test('privacy changed during backoff survives the first resumed media update', async (t) => {
  const backend = new MockBackend();
  t.after(() => backend.disconnect());
  const observed = observe(backend);
  await connect(backend, 'open');
  await emitMeters();
  assert.equal(observed.meters.tx, true);

  const retry = backend.reconnect();
  assert.equal(observed.phase, 'reconnecting');
  assert.deepEqual(await backend.setSelf({ mute: true }), { mute: true, deafen: false });
  assert.deepEqual(await backend.setSelf({ deafen: true }), { mute: true, deafen: true });
  await retry;
  assert.equal(observed.phase, 'in_channel');
  await emitMeters();
  assert.equal(observed.firstResumedTx, false);
  assert.deepEqual(await backend.setSelf({}), { mute: true, deafen: true });
  await backend.disconnect();
  await assert.rejects(backend.setSelf({ mute: false }), /还没有连接/);
});

test('PTT capture clears held input and restores the previous or confirmed binding', async (t) => {
  const backend = new MockBackend();
  t.after(() => backend.disconnect());
  const observed = observe(backend);
  await connect(backend, 'ptt');
  const original = await backend.pttSettings();
  assert.equal(original.registered, true);
  await backend.setPtt(true);
  await emitMeters();
  assert.equal(observed.meters.tx, true);

  await backend.beginPttCapture();
  await backend.setPtt(true);
  await emitMeters();
  assert.equal(observed.meters.tx, false);
  assert.equal((await backend.pttSettings()).registered, false);
  await backend.finishPttCapture();
  assert.deepEqual(await backend.pttSettings(), original);
  await emitMeters();
  assert.equal(observed.meters.tx, false);

  await backend.beginPttCapture();
  await backend.finishPttCapture('Alt+KeyK');
  assert.deepEqual(await backend.pttSettings(), { key: 'Alt+KeyK', has_modifier: true, registered: true });
});
