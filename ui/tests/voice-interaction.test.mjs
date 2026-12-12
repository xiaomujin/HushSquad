import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MockBackend } from '../src/lib/ipc.ts';
import { audioFaultLabel } from '../src/lib/format.ts';
import { TauriBackend } from '../src/lib/tauri-backend.ts';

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
    onAudio(audio) { observed.audio = audio; },
    onMembers() {},
    onNet() {},
    onPerms() {},
  });
  return observed;
}

async function emitMeters() {
  await new Promise((resolve) => setTimeout(resolve, 60));
}

test('audio selection changes one stream and survives a reconnect without changing the chain', async (t) => {
  const backend = new MockBackend();
  t.after(() => backend.disconnect());
  const observed = observe(backend);
  await connect(backend, 'vad');
  const original = observed.audio;
  await backend.setAudioDevice(false, 'mock:headset');
  assert.equal(observed.phase, 'in_channel');
  assert.equal(observed.audio.output.name, '演示耳机');
  assert.deepEqual(observed.audio.input, original.input);
  assert.equal(observed.audio.chain, original.chain);
  await assert.rejects(backend.setAudioDevice(true, 'mock:headset'), /不可用/);
  assert.equal(observed.audio.output.name, '演示耳机');

  const retry = backend.reconnect();
  await backend.setAudioDevice(false, null);
  await retry;
  assert.deepEqual(observed.audio, original);
  await backend.disconnect();
  await assert.rejects(backend.setAudioDevice(true, null), /还没有连接/);
});

test('desktop sends explicit selectors and null defaults unchanged, including IPC errors', async (t) => {
  const calls = [];
  globalThis.window = { __TAURI_INTERNALS__: { invoke(command, args) {
    calls.push([command, args]);
    if (args.input) throw new Error('还没有连接');
  } } };
  t.after(() => { delete globalThis.window; });
  const backend = new TauriBackend();
  await backend.setAudioDevice(false, 'id:wasapi:output');
  await backend.setAudioDevice(false, null);
  await assert.rejects(backend.setAudioDevice(true, null), /还没有连接/);
  assert.deepEqual(calls, [
    ['set_audio_device', { input: false, selector: 'id:wasapi:output' }],
    ['set_audio_device', { input: false, selector: null }],
    ['set_audio_device', { input: true, selector: null }],
  ]);
});

test('audio warnings distinguish active recovery, retry and an unavailable stream', () => {
  assert.equal(audioFaultLabel({ kind: 'recovering' }), '恢复中');
  assert.equal(audioFaultLabel({ kind: 'retrying' }), '自动重试中');
  assert.equal(audioFaultLabel({ kind: 'other' }), '不可用');
});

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
