import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MockBackend } from '../src/lib/ipc.ts';
import { audioChainLabel, audioFaultLabel } from '../src/lib/format.ts';
import { TauriBackend } from '../src/lib/tauri-backend.ts';

async function connect(backend, mode, audio) {
  await backend.connect({
    audio,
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

test('echo status follows the live snapshot, including direct mode and fallback', () => {
  assert.equal(audioChainLabel(null), '无采集处理链');
  assert.equal(audioChainLabel({ chain: 'none', echo_cancellation: true }), '直通 + AEC');
  assert.equal(audioChainLabel({ chain: 'none', echo_cancellation: false, echo_error: 'unavailable' }), '直通');
  assert.equal(audioChainLabel({ chain: 'highpass,rnn,agc2', echo_cancellation: true }), '高通 + RNNoise + AEC');
});

test('echo switches independently and keeps the last backoff preference without stale snapshots', async (t) => {
  const backend = new MockBackend();
  t.after(() => backend.disconnect());
  const observed = observe(backend);
  await assert.rejects(backend.setEchoCancellation(true), /还没有连接/);
  await connect(backend, 'vad', { mic: null, speaker: null, chain: 'none', echo_cancellation: true });
  assert.equal(observed.audio.echo_cancellation, true);
  assert.equal(observed.audio.echo_error, null);
  await backend.setAudioDevice(false, 'mock:headset');
  assert.equal(observed.audio.echo_cancellation, true);
  const active = observed.audio;
  await backend.setEchoCancellation(false);
  assert.deepEqual(observed.audio, { ...active, echo_cancellation: false });
  const beforeRetry = observed.audio;
  const retry = backend.reconnect();
  await backend.setEchoCancellation(false);
  await backend.setEchoCancellation(true);
  assert.equal(observed.phase, 'reconnecting');
  assert.equal(observed.audio, beforeRetry);
  await retry;
  assert.deepEqual(observed.audio, active);
  await backend.disconnect();
  await assert.rejects(backend.setEchoCancellation(false), /还没有连接/);
  await connect(backend, 'vad');
  assert.equal(observed.audio.echo_cancellation, false);
});

test('desktop forwards the echo flag and propagates IPC failures', async (t) => {
  const calls = [];
  globalThis.window = { __TAURI_INTERNALS__: { invoke(command, args) {
    calls.push([command, args]);
    if (!args.enabled) throw new Error('还没有连接');
  } } };
  t.after(() => { delete globalThis.window; });
  const backend = new TauriBackend();
  await backend.setEchoCancellation(true);
  await assert.rejects(backend.setEchoCancellation(false), /还没有连接/);
  assert.deepEqual(calls, [
    ['set_echo_cancellation', { enabled: true }],
    ['set_echo_cancellation', { enabled: false }],
  ]);
});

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
