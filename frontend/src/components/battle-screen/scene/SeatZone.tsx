import { memo, type CSSProperties } from 'react';

import type { Seat } from '../../../types/match';
import { MahjongTile } from '../MahjongTile';
import { MeldRack } from '../MeldRack';

import type { TableSeatScene } from './sceneModel';

interface SeatZoneProps {
  scene: TableSeatScene;
  discards: string[];
  discardIsTsumogiri?: boolean[];
  activeSeat: Seat;
  lastDiscardSeat: Seat | null;
  selectedTileCode: string | null;
  hasSpotlightDiscard: boolean;
  onPlayerInfoDoubleClick?: (absoluteSeat: number) => void;
}

function getMeldRackPositionStyle(seat: Seat): CSSProperties {
  const offset = 'calc(100% + clamp(0.4rem, 1vw, 0.8rem))';

  if (seat === 'left' || seat === 'right') {
    return {
      left: '50%',
      right: 'auto',
      top: 'auto',
      bottom: offset,
      transform: 'translateX(-50%)',
    };
  }

  return {
    left: offset,
    right: 'auto',
    top: '50%',
    bottom: 'auto',
    transform: 'translateY(-50%)',
  };
}

function getPlayerInfoName(player: TableSeatScene['player']) {
  if (!player) {
    return '';
  }

  const title = player.title?.trim();
  if (!title || player.seatType === 'bot') {
    return player.name;
  }

  return `${player.name}-${title}`;
}

export const SeatZone = memo(function SeatZone({
  scene,
  discards,
  discardIsTsumogiri,
  activeSeat,
  lastDiscardSeat,
  selectedTileCode,
  hasSpotlightDiscard,
  onPlayerInfoDoubleClick,
}: SeatZoneProps) {
  const { player, seat } = scene;
  const playerInfoName = getPlayerInfoName(player);
  const isOfflinePlayer = player?.connected === false;
  const mutedStatPlateClass = scene.shouldMuteWaitingStats || isOfflinePlayer ? ' table-stage__stat-plate--muted' : '';

  return (
    <div
      className={`table-stage__seat-zone table-stage__seat-zone--${seat}`}
      style={scene.zoneStyle}
      data-seat={seat}
    >
      {player ? (
        <div
          className={`table-stage__player-edge-info table-stage__player-edge-info--${seat} ${player.isReadyHand ? 'table-stage__player-edge-info--tenpai' : ''}`}
        >
          <div className="table-stage__player-stats">
            <div
              className={`table-stage__stat-plate table-stage__stat-plate--seat${isOfflinePlayer ? ' table-stage__stat-plate--muted' : ''}`}
              data-player-name={playerInfoName}
              data-absolute-seat={player.absoluteSeat}
              data-player-color-slot={player.colorSlot}
              onDoubleClick={() => {
                if (typeof player.absoluteSeat === 'number') {
                  onPlayerInfoDoubleClick?.(player.absoluteSeat);
                }
              }}
            >
              <FanIcon className="table-stage__stat-icon" />
              <span className="table-stage__stat-value">{scene.windLabel}</span>
            </div>
            <div
              className={`table-stage__stat-plate table-stage__stat-plate--score${mutedStatPlateClass}`}
              title="分数"
            >
              <IngotIcon className="table-stage__stat-icon" />
              <span className="table-stage__stat-value">{player.score?.toLocaleString() ?? 0}</span>
            </div>
            <div
              className={`table-stage__stat-plate table-stage__stat-plate--flower${mutedStatPlateClass}`}
              title="花牌数量"
            >
              <LotusIcon className="table-stage__stat-icon" />
              <span className="table-stage__stat-value">{player.flowerCount ?? 0}</span>
            </div>
            <div
              className={`table-stage__stat-plate table-stage__stat-plate--hand${mutedStatPlateClass}`}
              title="手牌数量"
            >
              <TileStackIcon className="table-stage__stat-icon" />
              <span className="table-stage__stat-value">{player.concealedCount ?? 0}</span>
            </div>
            {player.showSelectedMultiplier ? (
              <div
                className={`table-stage__stat-plate table-stage__stat-plate--multiplier table-stage__stat-plate--multiplier-${player.selectedMultiplier ?? 1}${mutedStatPlateClass}`}
                title="本局自选倍率"
              >
                <MultiplierIcon className="table-stage__stat-icon" />
                <span className="table-stage__stat-value">×{player.selectedMultiplier ?? 1}</span>
              </div>
            ) : null}
            {player.isReadyHand ? (
              <div className="table-stage__stat-plate table-stage__stat-plate--tenpai" title="已听牌">
                <ReadyIcon className="table-stage__stat-icon" />
                <span className="table-stage__stat-value">听</span>
                <div className="table-stage__tenpai-glow" />
              </div>
            ) : null}
          </div>
        </div>
      ) : null}

      <div className={`table-stage__seat-group table-stage__seat-group--${seat}`}>
        <div
          className={`table-stage__river table-stage__river--${seat} ${activeSeat === seat ? 'table-stage__river--active' : ''}`.trim()}
        >
          <div
            className={`table-stage__river-track table-stage__river-track--${seat}`}
            style={scene.trackStyle}
          >
            {discards.map((tile, index) => {
              const isLastDiscard = lastDiscardSeat === seat && index === discards.length - 1;
              const isSpotlightHidden = isLastDiscard && hasSpotlightDiscard;
              const isTsumogiri = Boolean(discardIsTsumogiri?.[index]);

              return (
                <MahjongTile
                  key={`river-${seat}-${index}-${tile}`}
                  code={tile}
                  variant="discard"
                  isLastDiscard={isLastDiscard}
                  isTsumogiri={isTsumogiri}
                  relatedTileCode={selectedTileCode}
                  style={isSpotlightHidden ? { visibility: 'hidden' } : undefined}
                />
              );
            })}
          </div>
        </div>

        {player && scene.hasMelds ? (
          <div
            className={`table-stage__melds table-stage__melds--${seat} ${scene.isDenseMeldRack ? 'table-stage__melds--dense' : ''}`.trim()}
            style={getMeldRackPositionStyle(seat)}
          >
            <MeldRack
              seat={seat}
              melds={player.melds}
              ariaLabel={`${player.name} melds`}
              selectedTileCode={selectedTileCode}
            />
          </div>
        ) : null}
      </div>
    </div>
  );
});

function FanIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      <path d="M16 26C16 26 6 22 4 14C4 8 8 6 16 6C24 6 28 8 28 14C26 22 16 26 16 26Z" opacity="0.25" />
      <path d="M16 24L6 14C6 11 10 8 16 8C22 8 26 11 26 14L16 24Z" />
      <path d="M16 24L16 8" fill="none" stroke="currentColor" strokeWidth="1" opacity="0.5" />
      <path d="M16 24L11 10" fill="none" stroke="currentColor" strokeWidth="1" opacity="0.3" />
      <path d="M16 24L21 10" fill="none" stroke="currentColor" strokeWidth="1" opacity="0.3" />
    </svg>
  );
}

function IngotIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      <path d="M16 8C11 8 7 11 7 15V17C7 21 11 24 16 24C21 24 25 21 25 17V15C25 11 21 8 16 8Z" opacity="0.25" />
      <path d="M16 10C12.5 10 9.5 12.5 9.5 15.5V16.5C9.5 19.5 12.5 22 16 22C19.5 22 22.5 19.5 22.5 16.5V15.5C22.5 12.5 19.5 10 16 10Z" />
      <path d="M9.5 15.5C9.5 12.5 12.5 10 16 10C19.5 10 22.5 12.5 22.5 15.5" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" />
    </svg>
  );
}

function LotusIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      <path d="M16 26C16 26 8 21 8 14C8 9 12 6 16 6C20 6 24 9 24 14C24 21 16 26 16 26Z" opacity="0.25" />
      <path d="M16 24C12 20 10 16 10 12C10 10 12 11 16 15C20 11 22 10 22 12C22 16 20 20 16 24Z" />
      <path d="M10 12C10 10 12 11 16 15L16 6" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M22 12C22 10 20 11 16 15" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function TileStackIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      <rect x="6" y="11" width="13" height="17" rx="2" opacity="0.25" />
      <rect x="13" y="4" width="13" height="17" rx="2" />
      <rect x="13" y="4" width="13" height="17" rx="2" fill="none" stroke="currentColor" strokeWidth="1.5" />
    </svg>
  );
}

function ReadyIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      <circle cx="16" cy="16" r="10" opacity="0.2" />
      <path d="M16 8C11.6 8 8 11.6 8 16C8 20.4 11.6 24 16 24C20.4 24 24 20.4 24 16C24 11.6 20.4 8 16 8ZM16 22C12.7 22 10 19.3 10 16C10 12.7 12.7 10 16 10C19.3 10 22 12.7 22 16C22 19.3 19.3 22 16 22Z" />
      <path d="M16 12C13.8 12 12 13.8 12 16C12 18.2 13.8 20 16 20C18.2 20 20 18.2 20 16C20 13.8 18.2 12 16 12Z" className="table-stage__tenpai-pulse" />
    </svg>
  );
}

function MultiplierIcon({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 32 32" className={className} fill="currentColor">
      {/* Background outline octagonal/shield shape for premium Chinese aesthetic */}
      <path d="M16 3 L26 8 V20 L16 29 L6 20 V8 Z" opacity="0.25" />
      {/* Outer border line */}
      <path d="M16 5.5 L24 9.5 V18.5 L16 26.5 L8 18.5 V9.5 Z" fill="none" stroke="currentColor" strokeWidth="1.5" />
      {/* Clean multiplication sign + inner chevrons representing multiplying effect */}
      <path d="M13 13 L19 19 M19 13 L13 19" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" />
      <path d="M16 9 L20 12" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" opacity="0.6" />
      <path d="M16 9 L12 12" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" opacity="0.6" />
    </svg>
  );
}
