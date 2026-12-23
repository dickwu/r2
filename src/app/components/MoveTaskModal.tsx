'use client';

import { useTranslation } from 'react-i18next';
import { useEffect, useState, useMemo, useCallback } from 'react';
import { Modal, Button, Empty, App, Tabs, Badge, Popconfirm } from 'antd';
import { invoke } from '@tauri-apps/api/core';
import { useAntdModalFocusable } from '@/app/hooks/useAntdModalFocusable';
import { Virtuoso } from 'react-virtuoso';
import {
  useMoveStore,
  selectPendingCount,
  isMoveAwaitingAction,
  selectActiveCount,
  selectDownloadingCount,
  selectUploadingCount,
  selectFinishingCount,
  selectPausedCount,
  selectFinishedCount,
  selectHasInProgressMoves,
  MoveSession,
  MoveTask,
} from '@/app/stores/moveStore';
import { useAccountStore, type ProviderAccount } from '@/app/stores/accountStore';
import MoveTaskItem from '@/app/components/MoveTaskItem';
import type { StorageConfig } from '@/app/lib/r2cache';
import {
  buildSourceConfigFromAccounts,
  buildDestinationConfigFromAccounts,
  type MoveConfigInput,
} from '@/app/utils/moveConfig';
import { resumeSavedMove } from '@/app/lib/moveRecovery';

interface MoveTaskModalProps {
  storageConfig?: StorageConfig | null;
}

export default function MoveTaskModal({ storageConfig }: MoveTaskModalProps) {
  const tasks = useMoveStore((state) => state.tasks);
  const modalOpen = useMoveStore((state) => state.modalOpen);
  const setModalOpen = useMoveStore((state) => state.setModalOpen);
  const loadFromDatabase = useMoveStore((state) => state.loadFromDatabase);
  const focusable = useAntdModalFocusable();

  const pendingCount = useMoveStore(selectPendingCount);
  const activeCount = useMoveStore(selectActiveCount);
  const downloadingCount = useMoveStore(selectDownloadingCount);
  const uploadingCount = useMoveStore(selectUploadingCount);
  const finishingCount = useMoveStore(selectFinishingCount);
  const pausedCount = useMoveStore(selectPausedCount);
  const finishedCount = useMoveStore(selectFinishedCount);
  const hasInProgressMoves = useMoveStore(selectHasInProgressMoves);

  const accounts = useAccountStore((state) => state.accounts);
  const loadAccounts = useAccountStore((state) => state.loadAccounts);

  const [activeTab, setActiveTab] = useState<'pending' | 'finishing' | 'attention' | 'finished'>(
    'pending'
  );

  const { message } = App.useApp();
  const { t } = useTranslation();

  // In Progress: tasks actively transferring or waiting (excludes finishing)
  const inProgressTasks = useMemo(() => {
    const filtered = tasks.filter(
      (t) =>
        t.status === 'pending' ||
        t.status === 'downloading' ||
        (t.status === 'uploading' && t.progress < 100) ||
        t.status === 'paused'
    );
    // Sort order: active transfers first, then paused, then pending
    const getSortOrder = (task: MoveTask): number => {
      if (task.status === 'downloading') return 0;
      if (task.status === 'uploading') return 1;
      if (task.status === 'paused') return 2;
      if (task.status === 'pending') return 3;
      return 10;
    };
    return filtered.sort((a, b) => getSortOrder(a) - getSortOrder(b));
  }, [tasks]);

  // Finishing: tasks completing in background (upload at 100% or deleting)
  const finishingTasks = useMemo(() => {
    const filtered = tasks.filter(
      (t) =>
        t.status === 'finishing' ||
        t.status === 'deleting' ||
        (t.status === 'uploading' && t.progress >= 100)
    );
    // Sort by status: deleting first, then uploading at 100%
    return filtered.sort((a, b) => {
      if (a.status === 'deleting' && b.status !== 'deleting') return -1;
      if (a.status !== 'deleting' && b.status === 'deleting') return 1;
      return 0;
    });
  }, [tasks]);

  const attentionTasks = useMemo(
    () => tasks.filter((task) => isMoveAwaitingAction(task.status)),
    [tasks]
  );

  const finishedTasks = useMemo(
    () =>
      tasks.filter(
        (t) => t.status === 'success' || t.status === 'error' || t.status === 'cancelled'
      ),
    [tasks]
  );

  // Count for In Progress tab (excludes finishing)
  const inProgressTabCount = pendingCount + activeCount + pausedCount;

  const moveBucket = storageConfig?.bucket;
  const moveAccountId = storageConfig?.accountId;
  const reloadTasksFromDatabase = useCallback(async () => {
    try {
      // Load global active tasks and merge source history for all known source queues.
      const activeSessions = await invoke<MoveSession[]>('get_all_active_move_tasks');
      const currentTasksSnapshot = useMoveStore.getState().tasks;
      const targets = new Map<string, { sourceBucket: string; sourceAccountId: string }>();

      if (moveBucket && moveAccountId) {
        targets.set(`${moveAccountId}:${moveBucket}`, {
          sourceBucket: moveBucket,
          sourceAccountId: moveAccountId,
        });
      }

      for (const task of useMoveStore.getState().tasks) {
        const key = `${task.sourceAccountId}:${task.sourceBucket}`;
        if (!targets.has(key)) {
          targets.set(key, {
            sourceBucket: task.sourceBucket,
            sourceAccountId: task.sourceAccountId,
          });
        }
      }

      const targetList = Array.from(targets.values());
      const sourceResults = await Promise.allSettled(
        targetList.map((target) => invoke<MoveSession[]>('get_move_tasks', target))
      );

      const byId = new Map<string, MoveSession>();
      for (const session of activeSessions) {
        byId.set(session.id, session);
      }
      const failedSourceKeys = new Set<string>();
      for (const [index, result] of sourceResults.entries()) {
        if (result.status === 'fulfilled') {
          for (const session of result.value) {
            byId.set(session.id, session);
          }
          continue;
        }

        const failedTarget = targetList[index];
        if (failedTarget) {
          failedSourceKeys.add(`${failedTarget.sourceAccountId}:${failedTarget.sourceBucket}`);
        }
      }

      // Preserve previously known tasks for sources that failed to reload,
      // so transient per-source fetch failures do not make tasks disappear.
      if (failedSourceKeys.size > 0) {
        for (const task of currentTasksSnapshot) {
          const sourceKey = `${task.sourceAccountId}:${task.sourceBucket}`;
          if (!failedSourceKeys.has(sourceKey) || byId.has(task.id)) continue;

          byId.set(task.id, {
            id: task.id,
            source_key: task.sourceKey,
            dest_key: task.destKey,
            source_bucket: task.sourceBucket,
            source_account_id: task.sourceAccountId,
            source_provider: task.sourceProvider,
            dest_bucket: task.destBucket,
            dest_account_id: task.destAccountId,
            dest_provider: task.destProvider,
            delete_original: task.deleteOriginal,
            file_size: task.fileSize,
            progress: Math.round(task.progress),
            status: task.status,
            error: task.error || null,
            created_at: 0,
            updated_at: Date.now(),
          });
        }
      }

      const mergedSessions = Array.from(byId.values()).sort((a, b) => b.updated_at - a.updated_at);
      loadFromDatabase(mergedSessions);
    } catch (e) {
      console.error('Failed to reload move tasks:', e);
    }
  }, [moveBucket, moveAccountId, loadFromDatabase]);

  // Load accounts and refresh tasks in background when modal opens (no loading spinner)
  useEffect(() => {
    if (modalOpen) {
      loadAccounts().catch((e) => console.error('Failed to load accounts:', e));
      reloadTasksFromDatabase();
    }
  }, [modalOpen, loadAccounts, reloadTasksFromDatabase]);

  const handleClose = () => {
    setModalOpen(false);
  };

  const collectSourceTargets = useCallback((taskList: MoveTask[]) => {
    const targets = new Map<string, { sourceBucket: string; sourceAccountId: string }>();
    for (const task of taskList) {
      const key = `${task.sourceAccountId}:${task.sourceBucket}`;
      if (!targets.has(key)) {
        targets.set(key, {
          sourceBucket: task.sourceBucket,
          sourceAccountId: task.sourceAccountId,
        });
      }
    }
    return Array.from(targets.values());
  }, []);

  const handlePauseAll = async () => {
    const pauseTargets = new Map<string, { sourceBucket: string; sourceAccountId: string }>();
    for (const task of inProgressTasks) {
      const shouldPause =
        task.status === 'pending' ||
        task.status === 'downloading' ||
        (task.status === 'uploading' && task.progress < 100);

      if (!shouldPause) continue;

      const key = `${task.sourceAccountId}:${task.sourceBucket}`;
      if (!pauseTargets.has(key)) {
        pauseTargets.set(key, {
          sourceBucket: task.sourceBucket,
          sourceAccountId: task.sourceAccountId,
        });
      }
    }

    if (pauseTargets.size === 0) {
      message.info(t('moves.noActive'));
      return;
    }

    try {
      const results = await Promise.allSettled(
        Array.from(pauseTargets.values()).map((target) => invoke<number>('pause_all_moves', target))
      );

      let pausedCount = 0;
      let failedQueues = 0;
      for (const result of results) {
        if (result.status === 'fulfilled') {
          pausedCount += result.value;
        } else {
          failedQueues += 1;
        }
      }

      await reloadTasksFromDatabase();

      if (failedQueues > 0) {
        message.warning(t('moves.pausedPartial', { count: pausedCount, failed: failedQueues }));
        return;
      }

      if (pausedCount > 0) {
        message.success(t('moves.paused', { count: pausedCount }));
      } else {
        message.info(t('moves.nonePaused'));
      }
    } catch (e) {
      console.error('Failed to pause moves:', e);
      message.error(t('moves.pauseFailed'));
    }
  };

  const handleStartAll = async () => {
    try {
      // Get tasks to start (pending or paused in local state)
      const pendingTargets = inProgressTasks.filter(
        (task) => task.status === 'pending' || task.status === 'paused'
      );
      if (pendingTargets.length === 0) {
        message.info(t('moves.noQueued'));
        return;
      }

      const buildStartGroups = (snapshot: ProviderAccount[]) => {
        const groups = new Map<
          string,
          { sourceConfig: MoveConfigInput; destConfig: MoveConfigInput }
        >();
        let unresolvedTasks = 0;

        for (const task of pendingTargets) {
          const sourceConfig = buildSourceConfigFromAccounts(task, snapshot);
          const destConfig = buildDestinationConfigFromAccounts(task, snapshot);

          if (!sourceConfig || !destConfig) {
            unresolvedTasks += 1;
            console.warn(
              'Could not build move configs for task:',
              task.id,
              task.sourceProvider,
              task.sourceAccountId,
              '->',
              task.destProvider,
              task.destAccountId
            );
            continue;
          }

          const groupKey = `${sourceConfig.provider}:${sourceConfig.account_id}:${sourceConfig.bucket}|${destConfig.provider}:${destConfig.account_id}:${destConfig.bucket}`;
          if (!groups.has(groupKey)) {
            groups.set(groupKey, { sourceConfig, destConfig });
          }
        }

        return { groups, unresolvedTasks };
      };

      let { groups, unresolvedTasks } = buildStartGroups(accounts);

      if (groups.size === 0 || unresolvedTasks > 0) {
        // Account store may still be stale (async load + render lag), force a fresh read.
        await loadAccounts();
        const refreshedAccounts = useAccountStore.getState().accounts;
        const rebuilt = buildStartGroups(refreshedAccounts);
        groups = rebuilt.groups;
        unresolvedTasks = rebuilt.unresolvedTasks;
      }

      if (groups.size === 0) {
        message.error(t('moves.noCreds'));
        return;
      }

      // Install all current credentials before any resumed group can run.
      for (const group of groups.values()) {
        await invoke('start_move_queue', {
          sourceConfig: group.sourceConfig,
          destConfig: group.destConfig,
          deferStart: true,
        });
      }

      // Resume paused tasks for all source queues in view.
      const resumeTargets = new Map<string, { sourceBucket: string; sourceAccountId: string }>();
      for (const task of pendingTargets) {
        if (task.status !== 'paused') continue;
        const key = `${task.sourceAccountId}:${task.sourceBucket}`;
        if (!resumeTargets.has(key)) {
          resumeTargets.set(key, {
            sourceBucket: task.sourceBucket,
            sourceAccountId: task.sourceAccountId,
          });
        }
      }

      if (resumeTargets.size > 0) {
        await Promise.allSettled(
          Array.from(resumeTargets.values()).map((target) =>
            invoke<number>('resume_all_moves', target)
          )
        );
      }

      let startedGroups = 0;
      let failedGroups = 0;
      for (const group of groups.values()) {
        try {
          await invoke('start_move_queue', {
            sourceConfig: group.sourceConfig,
            destConfig: group.destConfig,
          });
          startedGroups += 1;
        } catch (error) {
          failedGroups += 1;
          console.error('Failed to start move queue group:', error);
        }
      }

      await reloadTasksFromDatabase();

      if (failedGroups > 0) {
        message.warning(
          t('moves.startedGroups', { started: startedGroups, failed: failedGroups }) +
            (unresolvedTasks > 0 ? t('moves.missingCredsSuffix', { count: unresolvedTasks }) : '')
        );
      } else if (unresolvedTasks > 0) {
        message.warning(t('moves.startingSkipped', { count: unresolvedTasks }));
      } else {
        message.success(t('moves.starting'));
      }
    } catch (e) {
      console.error('Failed to start moves:', e);
      message.error(t('moves.startFailed'));
    }
  };

  const handleResume = async (taskId: string) => {
    const task = tasks.find((item) => item.id === taskId);
    if (!task) return;
    try {
      await resumeSavedMove(task);
    } catch (error) {
      message.error(error instanceof Error ? error.message : String(error));
    }
  };

  const handleClearFinished = async () => {
    const targets = collectSourceTargets(finishedTasks);
    if (targets.length === 0) return;

    try {
      const results = await Promise.allSettled(
        targets.map((target) => invoke<number>('clear_finished_moves', target))
      );

      const failedCount = results.filter((result) => result.status === 'rejected').length;
      await reloadTasksFromDatabase();

      if (failedCount === targets.length) {
        message.error(t('moves.clearFinishedFailed'));
        return;
      }

      if (failedCount > 0) {
        message.warning(t('moves.clearedFinishedPartial', { failed: failedCount }));
      }
    } catch (e) {
      console.error('Failed to clear finished moves:', e);
      message.error(t('moves.clearFinishedFailed'));
    }
  };

  const handleClearAll = async () => {
    // Don't clear if any tasks are in progress (including deleting phase)
    if (hasInProgressMoves) return;
    const targets = collectSourceTargets(tasks);
    if (targets.length === 0) return;

    try {
      const results = await Promise.allSettled(
        targets.map((target) => invoke<number>('clear_all_moves', target))
      );

      const failedCount = results.filter((result) => result.status === 'rejected').length;
      await reloadTasksFromDatabase();

      if (failedCount === targets.length) {
        message.error(t('moves.clearAllFailed'));
        return;
      }

      if (failedCount > 0) {
        message.warning(t('moves.clearedPartial', { failed: failedCount }));
      }

      const kept = results.reduce(
        (sum, result) => sum + (result.status === 'fulfilled' ? result.value : 0),
        0
      );
      if (kept > 0) {
        message.warning(t('moves.clearedKept', { count: kept }));
      }
    } catch (e) {
      console.error('Failed to clear all moves:', e);
      message.error(t('moves.clearAllFailed'));
    }
  };

  const renderTaskList = (taskList: MoveTask[]) => {
    if (taskList.length === 0) {
      return <Empty image={Empty.PRESENTED_IMAGE_SIMPLE} description={t('moves.none')} />;
    }
    return (
      <Virtuoso
        className="move-task-list"
        style={{ height: 350 }}
        data={taskList}
        computeItemKey={(_index, task) => task.id}
        itemContent={(index, task) => (
          <MoveTaskItem key={task.id} task={task} onResume={() => handleResume(task.id)} />
        )}
      />
    );
  };

  const tabItems = [
    {
      key: 'pending',
      label: (
        <span>
          {t('tasks.inProgress')}{' '}
          <Badge
            count={inProgressTabCount}
            showZero
            size="small"
            style={{
              backgroundColor:
                inProgressTabCount > 0 ? 'var(--color-link)' : 'var(--color-border-control-hover)',
            }}
          />
          {(downloadingCount > 0 || uploadingCount > 0) && (
            <span style={{ marginLeft: 6, color: 'var(--color-text-secondary)', fontSize: 12 }}>
              ({t('transfer.downUp', { down: downloadingCount, up: uploadingCount })})
            </span>
          )}
        </span>
      ),
      children: renderTaskList(inProgressTasks),
    },
    {
      key: 'finishing',
      label: (
        <span>
          {t('tasks.finishing')}{' '}
          <Badge
            count={finishingCount}
            showZero
            size="small"
            style={{
              backgroundColor:
                finishingCount > 0 ? 'var(--color-accent)' : 'var(--color-border-control-hover)',
            }}
          />
        </span>
      ),
      children: renderTaskList(finishingTasks),
    },
    {
      key: 'attention',
      label: (
        <span>
          {t('tasks.needsAttention')} <Badge count={attentionTasks.length} showZero size="small" />
        </span>
      ),
      children: renderTaskList(attentionTasks),
    },
    {
      key: 'finished',
      label: (
        <span>
          {t('tasks.finished')}{' '}
          <Badge
            count={finishedCount}
            showZero
            size="small"
            style={{
              backgroundColor:
                finishedCount > 0 ? 'var(--color-success)' : 'var(--color-border-control-hover)',
            }}
          />
        </span>
      ),
      children: renderTaskList(finishedTasks),
    },
  ];

  return (
    <Modal
      title={t('moves.title')}
      open={modalOpen}
      onCancel={handleClose}
      destroyOnHidden={false}
      focusable={focusable}
      footer={
        tasks.length > 0 ? (
          <div style={{ display: 'flex', justifyContent: 'space-between' }}>
            <div style={{ display: 'flex', gap: 8 }}>
              {activeTab === 'finished' && finishedCount > 0 && (
                <Button onClick={handleClearFinished} size="small">
                  {t('common.clearFinished')}
                </Button>
              )}
              {activeTab === 'pending' && (activeCount > 0 || pendingCount > 0) && (
                <Button onClick={handlePauseAll} size="small">
                  {t('tasks.pauseAll')}
                </Button>
              )}
              {activeTab === 'pending' && (pausedCount > 0 || pendingCount > 0) && (
                <Button onClick={handleStartAll} size="small" type="primary">
                  {pausedCount > 0 ? t('tasks.resumeAll') : t('tasks.startAll')}
                </Button>
              )}
            </div>
            <div>
              {!hasInProgressMoves && attentionTasks.length === 0 && tasks.length > 0 && (
                <Popconfirm
                  title={t('moves.clearAllTitle')}
                  description={t('moves.clearAllDesc')}
                  onConfirm={handleClearAll}
                  okText={t('common.clearAll')}
                  cancelText={t('common.cancel')}
                  okButtonProps={{ danger: true }}
                >
                  <Button size="small" danger>
                    {t('common.clearAll')}
                  </Button>
                </Popconfirm>
              )}
              <Button onClick={handleClose} style={{ marginLeft: 8 }}>
                {t('common.close')}
              </Button>
            </div>
          </div>
        ) : null
      }
      width={560}
    >
      <div className="cursor-default select-none">
        <Tabs
          activeKey={activeTab}
          onChange={(key) =>
            setActiveTab(key as 'pending' | 'finishing' | 'attention' | 'finished')
          }
          items={tabItems}
          size="small"
        />
      </div>
    </Modal>
  );
}
