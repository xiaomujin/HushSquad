import { backend } from './backend';
import type { SelfPrivacy } from './ipc';
import { app } from './state.svelte';

let connectionGeneration = 0;
let pttQuery = 0;
let captureOperation: Promise<void> = Promise.resolve();

export function resetSelfPrivacy(): void {
  connectionGeneration += 1;
  app.selfMute = false;
  app.deafen = false;
  app.selfPrivacyPending = false;
  app.echoPending = false;
}

/** 离线时只保存偏好；自动重连期间仍有逻辑会话，由后端保留最新设置。 */
export async function setEchoCancellation(enabled: boolean): Promise<void> {
  if (app.echoPending || app.phase === 'authenticating') return;
  const generation = connectionGeneration;
  app.echoPending = true;
  try {
    if (app.phase !== 'disconnected' && app.phase !== 'error') await backend.setEchoCancellation(enabled);
    if (generation === connectionGeneration) app.echoCancellation = enabled;
  } catch (error) {
    if (generation === connectionGeneration) app.notify(`切换回声消除失败：${error}`);
  } finally {
    if (generation === connectionGeneration) app.echoPending = false;
  }
}

/** Update all self controls from the logical connection's acknowledged local state. */
export async function setSelfPrivacy(patch: Partial<SelfPrivacy>): Promise<void> {
  if (!app.canSetSelfPrivacy || app.selfPrivacyPending) return;
  const generation = connectionGeneration;
  app.selfPrivacyPending = true;
  try {
    const privacy = await backend.setSelf(patch);
    if (generation !== connectionGeneration) return;
    app.selfMute = privacy.mute;
    app.deafen = privacy.deafen;
  } catch (error) {
    if (generation === connectionGeneration) app.notify(`更改语音状态失败：${error}`);
  } finally {
    if (generation === connectionGeneration) app.selfPrivacyPending = false;
  }
}

export async function refreshPtt(): Promise<void> {
  const query = ++pttQuery;
  try {
    const settings = await backend.pttSettings();
    if (query !== pttQuery) return;
    app.pttKey = settings.key;
    app.pttHasModifier = settings.has_modifier;
    app.pttRegistered = settings.registered && (app.phase === 'in_channel' || app.phase === 'joining');
  } catch {
    if (query === pttQuery) app.pttRegistered = false;
  }
}

/** Preserve begin/finish order even when the settings screen closes and is reopened. */
export function changePttCapture(active: boolean, key?: string): Promise<void> {
  const operation = captureOperation.then(() => active ? backend.beginPttCapture() : backend.finishPttCapture(key));
  captureOperation = operation.catch(() => {});
  return operation;
}
