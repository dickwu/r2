import { describe, expect, test } from 'bun:test';
import { countActiveTransfers } from './activeWork';

describe('activeWork', () => {
  test('counts only transfers still running or waiting', () => {
    expect(
      countActiveTransfers(
        [{ status: 'uploading' }, { status: 'queued' }, { status: 'success' }, { status: 'error' }],
        [{ status: 'pending' }, { status: 'completed' }],
        [{ status: 'finishing' }, { status: 'failed' }]
      )
    ).toBe(4);
  });
});
