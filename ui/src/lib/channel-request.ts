/** 频道操作超时只结束本地等待，服务器可能仍在处理。 */
export const CHANNEL_REQUEST_TIMEOUT_MS = 10_000;

/** 一个界面一次只等待一个频道操作的结果。 */
export class ChannelRequest {
  #cancelActive: (() => void) | undefined;

  start(
    run: () => Promise<void>,
    onResult: (error?: string) => void,
    timeoutMs = CHANNEL_REQUEST_TIMEOUT_MS,
  ): boolean {
    if (this.#cancelActive) return false;

    const cancel = () => {
      clearTimeout(timer);
      this.#cancelActive = undefined;
    };
    const finish = (error?: string) => {
      // 超时、关闭或重试后，旧请求的完成结果只由服务器快照体现。
      if (this.#cancelActive !== cancel) return;
      cancel();
      onResult(error);
    };
    const timer = setTimeout(() => finish('等待服务器响应超时，操作结果未知'), timeoutMs);
    this.#cancelActive = cancel;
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

  cancel(): void {
    this.#cancelActive?.();
  }
}
