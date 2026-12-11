import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ChannelRequest } from '../src/lib/channel-request.ts';
import { MockBackend } from '../src/lib/ipc.ts';

function deferred() {
  return Promise.withResolvers();
}

for (const settleOld of ['resolve', 'reject']) {
  test(`a late ${settleOld} from a timed-out request cannot finish its retry`, async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const request = new ChannelRequest();
    const old = deferred();
    const retry = deferred();
    const results = [];

    assert.equal(request.start(() => old.promise, (error) => results.push(error), 50), true);
    assert.equal(request.start(() => assert.fail('duplicate operation ran'), () => {}), false);
    t.mock.timers.tick(50);
    assert.match(results[0], /超时/);
    assert.equal(request.start(() => retry.promise, (error) => results.push(error)), true);

    old[settleOld]('old result');
    await Promise.resolve();
    assert.equal(results.length, 1);
    assert.equal(request.start(() => assert.fail('retry stopped waiting'), () => {}), false);

    retry.resolve();
    await Promise.resolve();
    assert.deepEqual(results, ['等待服务器响应超时，操作结果未知', undefined]);
  });
}

test('cancelling a request clears its later failure callback', async () => {
  const request = new ChannelRequest();
  const pending = deferred();
  const results = [];
  request.start(() => pending.promise, (error) => results.push(error));
  request.cancel();
  pending.reject('late error');
  await Promise.resolve();
  assert.deepEqual(results, []);
});

for (const settle of ['resolve', 'reject', 'timeout']) {
  test(`a closed editor reports ${settle} through the detached handler`, async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const request = new ChannelRequest();
    const pending = deferred();
    const results = [];
    assert.equal(request.start(() => pending.promise, () => assert.fail('closed editor received a result'), 50), true);
    request.detach((error) => results.push(error));
    assert.equal(request.start(() => assert.fail('detaching allowed a duplicate request'), () => {}), false);

    if (settle === 'timeout') {
      t.mock.timers.tick(50);
      pending.resolve();
    } else {
      pending[settle]('server rejected the request');
    }
    await Promise.resolve();

    const expected = { resolve: undefined, reject: 'server rejected the request', timeout: '等待服务器响应超时，操作结果未知' };
    assert.deepEqual(results, [expected[settle]]);
  });
}

test('mock channel failures only reject their own calls', async () => {
  const backend = new MockBackend();
  const snapshots = [];
  const notices = [];
  const unsubscribe = backend.subscribe({
    onChannels: (channels) => snapshots.push(channels),
    onNotice: (message) => notices.push(message),
  });

  try {
    await backend.createChannel(0, '测试频道', 0, 33);
    const created = snapshots.at(-1).find(({ name }) => name === '测试频道');
    assert.equal(created.max_users, 33);
    const initial = snapshots.length;
    await assert.rejects(backend.createChannel(0, '测试频道', 0, 0), /同级已经有/);
    await assert.rejects(backend.updateChannel(created.id, { maxUsers: 34 }), /人数上限/);
    await assert.rejects(backend.moveChannel(created.id, created.id, 0), /自己的子树/);
    await assert.rejects(backend.deleteChannel(999), /频道不存在/);
    assert.equal(snapshots.length, initial);
    assert.deepEqual(notices, []);

    await backend.updateChannel(created.id, { name: '改名成功', maxUsers: 0 });
    await backend.moveChannel(created.id, 1, 0);
    assert.deepEqual(
      snapshots.at(-1).find(({ id }) => id === created.id),
      { ...created, name: '改名成功', max_users: 0, parent: 1, position: 0 },
    );
    await backend.deleteChannel(created.id);
    assert.equal(snapshots.at(-1).some(({ id }) => id === created.id), false);
  } finally {
    unsubscribe();
  }
});
