'use client';

import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { useUpdateStore } from '@/app/stores/updateStore';
import ReleaseNotesModal from '@/app/components/updates/ReleaseNotesModal';
import WhatsNewNotice from '@/app/components/updates/WhatsNewNotice';

/**
 * Mac App Store edition: the App Store delivers updates, so the app has no
 * self-updater. The status bar only shows the version; the release notes and
 * the "What's new" notice stay available from Settings.
 */
export default function UpdateChecker() {
  const { t } = useTranslation();
  const currentVersion = useUpdateStore((s) => s.currentVersion);
  const openReleaseNotes = useUpdateStore((s) => s.openReleaseNotes);

  useEffect(() => {
    void useUpdateStore.getState().init();
  }, []);

  return (
    <>
      <button
        type="button"
        className="sb-update sb-update-muted sb-version"
        onClick={openReleaseNotes}
        title={t('settings.releaseNotes')}
      >
        {currentVersion ? `v${currentVersion}` : ''}
      </button>
      <ReleaseNotesModal />
      <WhatsNewNotice />
    </>
  );
}
