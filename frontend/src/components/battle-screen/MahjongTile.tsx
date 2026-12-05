import { memo } from 'react';

import { getTileAsset } from '../../lib/tileAssets';
import { formatTileName } from '../../lib/tileNames';

interface MahjongTileProps {
  code: string;
  variant: 'hand' | 'discard';
  isSelected?: boolean;
  isDrawn?: boolean;
  isLastDiscard?: boolean;
  isTsumogiri?: boolean;
  isDisabled?: boolean;
  isFaceDown?: boolean;
  relatedTileCode?: string | null;
  className?: string;
  style?: React.CSSProperties;
}

export const MahjongTile = memo(function MahjongTile({
  code,
  variant,
  isSelected = false,
  isDrawn = false,
  isLastDiscard = false,
  isTsumogiri = false,
  isDisabled = false,
  isFaceDown = false,
  relatedTileCode = null,
  className,
  style,
}: MahjongTileProps) {
  const asset = isFaceDown ? { kind: 'blank' as const } : getTileAsset(code);
  const tileName = isFaceDown ? '牌背' : formatTileName(code, code);
  const isRelatedHighlight = !isFaceDown && variant !== 'hand' && relatedTileCode === code;
  const isTsumogiriDiscard = !isFaceDown && variant === 'discard' && isTsumogiri;
  const classes = [
    'mahjong-tile',
    'mahjong-tile--retro',
    `mahjong-tile--${variant}`,
    isSelected ? 'mahjong-tile--selected' : '',
    isDrawn ? 'mahjong-tile--drawn' : '',
    isLastDiscard ? 'mahjong-tile--last-discard' : '',
    isTsumogiriDiscard ? 'mahjong-tile--tsumogiri' : '',
    isDisabled ? 'mahjong-tile--disabled' : '',
    isRelatedHighlight ? 'mahjong-tile--related-highlight' : '',
    className ?? '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <span
      className={classes}
      style={style}
      data-testid="mahjong-tile"
      data-tsumogiri={isTsumogiriDiscard ? 'true' : undefined}
      title={isTsumogiriDiscard ? `${tileName}（摸切）` : undefined}
      aria-label={`${tileName}`}
    >
      <span className="mahjong-tile__shell">
        <span className="mahjong-tile__face-area">
          <span className="mahjong-tile__face-viewport">
            {asset.kind === 'image' ? (
              <img
                className="mahjong-tile__face-image"
                src={asset.src}
                alt={`${tileName}牌面`}
                data-asset-name={asset.assetName}
              />
            ) : asset.kind === 'blank' ? (
              <span className="mahjong-tile__face-blank" aria-hidden="true" />
            ) : (
              <span className="mahjong-tile__face-placeholder" aria-hidden="true" />
            )}
          </span>
        </span>
      </span>
    </span>
  );
});
