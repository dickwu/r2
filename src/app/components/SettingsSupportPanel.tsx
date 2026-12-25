'use client';

import { useCallback, useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { App, Button } from 'antd';
import { CoffeeOutlined, GithubOutlined, GlobalOutlined, HeartFilled } from '@ant-design/icons';
import { openExternal } from '@/app/components/updates/UpdateNotes';

/** Consumable tip products configured in App Store Connect. */
export const TIP_PRODUCT_IDS = [
  'com.lifefarmer.r2.tip.small',
  'com.lifefarmer.r2.tip.medium',
  'com.lifefarmer.r2.tip.large',
] as const;

const TIP_EMOJI: Record<(typeof TIP_PRODUCT_IDS)[number], string> = {
  'com.lifefarmer.r2.tip.small': '☕',
  'com.lifefarmer.r2.tip.medium': '🍰',
  'com.lifefarmer.r2.tip.large': '🎁',
};

/**
 * Optional "Buy me a coffee" tips. Hidden for the 1.0 App Store submission, which
 * ships without in-app purchases; set to true to offer the tips again.
 */
export const TIPS_ENABLED = false;

const OPEN_SOURCE_URL = 'https://r2.lifefarmer.ca';
const GITHUB_URL = 'https://github.com/dickwu/r2';

interface TipProduct {
  productId: string;
  title: string;
  description: string;
  formattedPrice?: string;
}

type LoadState = 'loading' | 'ready' | 'unavailable';

/**
 * Mac App Store edition: tells people that the open-source edition from
 * GitHub / r2.lifefarmer.ca has more features (mounting buckets, self-updates),
 * and offers optional consumable "Buy me a coffee" tips through StoreKit.
 */
export default function SettingsSupportPanel() {
  const { t } = useTranslation();
  const { message } = App.useApp();
  const [products, setProducts] = useState<TipProduct[]>([]);
  const [loadState, setLoadState] = useState<LoadState>('loading');
  const [buying, setBuying] = useState<string | null>(null);
  const [thanked, setThanked] = useState(false);

  const loadProducts = useCallback(async () => {
    // Yield first so no state update runs synchronously inside the mount effect.
    await Promise.resolve();
    try {
      const { getProducts } = await import('tauri-plugin-iap');
      const { products: found } = await getProducts([...TIP_PRODUCT_IDS], 'inapp');
      const ordered = TIP_PRODUCT_IDS.map((id) => found.find((p) => p.productId === id)).filter(
        (p): p is NonNullable<typeof p> => Boolean(p)
      );
      setProducts(ordered);
      setLoadState(ordered.length > 0 ? 'ready' : 'unavailable');
    } catch {
      setProducts([]);
      setLoadState('unavailable');
    }
  }, []);

  useEffect(() => {
    // Hidden tips must not query StoreKit for products.
    if (!TIPS_ENABLED) return;
    const timer = setTimeout(() => void loadProducts(), 0);
    return () => clearTimeout(timer);
  }, [loadProducts]);

  const retryLoad = () => {
    setLoadState('loading');
    void loadProducts();
  };

  const buy = async (productId: string) => {
    if (buying) return;
    setBuying(productId);
    try {
      const { purchase, PurchaseState } = await import('tauri-plugin-iap');
      const result = await purchase(productId, 'inapp');
      if (result.purchaseState === PurchaseState.PURCHASED) {
        setThanked(true);
        message.success(t('support.tip.thanks'));
      } else if (result.purchaseState === PurchaseState.PENDING) {
        message.info(t('support.tip.pending'));
      }
    } catch (error) {
      const text = String(error instanceof Error ? error.message : error);
      if (/cancel/i.test(text)) {
        // The person closed the App Store sheet; nothing to report.
      } else if (/pending/i.test(text)) {
        message.info(t('support.tip.pending'));
      } else {
        message.error(t('support.tip.failed'));
      }
    } finally {
      setBuying(null);
    }
  };

  return (
    <div className="settings-section-stack">
      <section className="settings-section">
        <div className="settings-section-head">
          <div>
            <h3>{t('support.openSource.title')}</h3>
            <p>{t('support.openSource.desc')}</p>
          </div>
        </div>
        <div className="mas-oss-card">
          <ul className="mas-oss-features">
            <li>{t('support.openSource.featureMount')}</li>
            <li>{t('support.openSource.featureUpdates')}</li>
            <li>{t('support.openSource.featurePlatforms')}</li>
          </ul>
          <div className="mas-oss-actions">
            <Button
              type="primary"
              icon={<GlobalOutlined />}
              onClick={() => openExternal(OPEN_SOURCE_URL)}
            >
              {t('support.openSource.download')}
            </Button>
            <Button icon={<GithubOutlined />} onClick={() => openExternal(GITHUB_URL)}>
              {t('support.openSource.github')}
            </Button>
          </div>
        </div>
      </section>

      {TIPS_ENABLED && (
        <section className="settings-section">
          <div className="settings-section-head">
            <div>
              <h3>
                <CoffeeOutlined style={{ marginRight: 6 }} />
                {t('support.tip.title')}
              </h3>
              <p>{t('support.tip.desc')}</p>
            </div>
          </div>

          {thanked && (
            <output className="mas-tip-thanks">
              <HeartFilled /> {t('support.tip.thanks')}
            </output>
          )}

          {loadState === 'loading' && <p className="mas-tip-status">{t('support.tip.loading')}</p>}

          {loadState === 'unavailable' && (
            <div className="mas-tip-status">
              <span>{t('support.tip.unavailable')}</span>
              <Button size="small" onClick={retryLoad}>
                {t('support.tip.retry')}
              </Button>
            </div>
          )}

          {loadState === 'ready' && (
            <div className="mas-tip-grid">
              {products.map((p) => (
                <button
                  key={p.productId}
                  type="button"
                  className="mas-tip-card"
                  disabled={buying !== null}
                  aria-busy={buying === p.productId}
                  onClick={() => void buy(p.productId)}
                >
                  <span className="mas-tip-emoji" aria-hidden="true">
                    {TIP_EMOJI[p.productId as keyof typeof TIP_EMOJI] ?? '☕'}
                  </span>
                  <span className="mas-tip-name">{p.title}</span>
                  <span className="mas-tip-desc">{p.description}</span>
                  <span className="mas-tip-price">
                    {buying === p.productId
                      ? t('support.tip.buying')
                      : (p.formattedPrice ?? t('support.tip.buy'))}
                  </span>
                </button>
              ))}
            </div>
          )}
          <p className="mas-tip-note">{t('support.tip.note')}</p>
        </section>
      )}
    </div>
  );
}
