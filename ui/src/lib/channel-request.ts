/** 频道操作超时只结束本地等待，服务器可能仍在处理。 */
export const CHANNEL_REQUEST_TIMEOUT_MS = 10_000;

/** 一个界面一次只等待一个频道操作的结果。 */
export class ChannelRequest {
  #cancelActive: (() => void) | undefined;
  #onResult: ((error?: string) => void) | undefined;

  start(
    run: () => Promise<void>,
    onResult: (error?: string) => void,
    timeoutMs = CHANNEL_REQUEST_TIMEOUT_MS,
  ): boolean {
    if (this.#cancelActive) return false;

    const cancel = () => {
      clearTimeout(timer);
      this.#cancelActive = undefined;
      this.#onResult = undefined;
    };
    const finish = (error?: string) => {
      // 旧请求即使晚到，也不能接管下一次提交。
      if (this.#cancelActive !== cancel) return;
      const report = this.#onResult;
      cancel();
      report?.(error);
    };
    const timer = setTimeout(() => finish('等待服务器响应超时，操作结果未知'), timeoutMs);
    this.#cancelActive = cancel;
    this.#onResult = onResult;
    void (async () => {
      try {
        await run();
      } catch (error) {
        finish(String(error));
        return;
      }
      finish();
    })();
    return true;
  }

  /** 弹层关闭后继续等待，改用全局反馈。 */
  detach(onResult: (error?: string) => void): void {
    if (this.#cancelActive) this.#onResult = onResult;
  }

  cancel(): void {
    this.#cancelActive?.();
  }
}
