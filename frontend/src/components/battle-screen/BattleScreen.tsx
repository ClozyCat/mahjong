import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from 'react';

import type {
  BattleActionId,
  BattleViewModel,
  ClaimActionId,
  QuickChatEmoji,
} from '../../types/match';
import type { ThemeId } from '../../lib/themes';
import { playClearComboSound, playHuSound, playItemPickUpSound, playReadyHandSound } from '../../lib/soundEffects';
import { BottomActionDock } from './BottomActionDock';
import { ResultOverlay } from './ResultOverlay';
import { DramaticRevealOverlay } from './DramaticRevealOverlay';
import { SETTLEMENT_CALLOUT_LINGER_MS } from './settlementTiming';
import { TableStage } from './TableStage';
import { SnakeOverlay } from './SnakeOverlay';
import {
  PlayerInviteDialog,
  type InviteDialogUser,
  type SentInviteStatus,
} from './PlayerInviteDialog';
import { EvaluationDialog } from './EvaluationDialog';
import { EvaluationPanel } from './EvaluationPanel';
import { LeaveTableConfirmDialog } from './LeaveTableConfirmDialog';
import type { EvaluationSessionResponse } from '../../types/match';

interface BattleScreenProps {
  viewModel: BattleViewModel;
  themeId: ThemeId;
  themeLabel: string;
  onCycleTheme: () => void;
  onTileSelect: (tileId: string) => void;
  onTileDoubleClick: (tileId: string) => void;
  onClaimCandidateSelect: (actionId: ClaimActionId, tileIds: string[]) => void;
  onClaimCandidateActivate: (actionId: ClaimActionId, tileIds: string[]) => void;
  onAction: (actionId: BattleActionId) => void;
  onLeaveTable: () => void;
  onInvitePlayer?: (userId: number) => void;
  onCreateEvaluation?: (subjectUserIds: number[]) => Promise<void> | void;
  onRefreshEvaluation?: () => void;
  onAddBot?: () => void;
  onRemoveBot?: () => void;
  onMinimumHuFanChange?: (minimumHuFan: NonNullable<BattleViewModel['waitingControls']>['minimumHuFan']) => void;
  onDealerRepeatChange?: (enabled: boolean) => void;
  onDealerDoubleChange?: (enabled: boolean) => void;
  onPlayerMultiplierSelectionChange?: (enabled: boolean) => void;
  onQuickChat?: (targetSeat: number, emoji: QuickChatEmoji) => void;
  onPointGesture?: (targetSeat: number) => void;
  isBgmEnabled?: boolean;
  onToggleBgm?: () => void;
  isVoiceEnabled?: boolean;
  isBotTakeoverEnabled?: boolean;
  isAutoPassKongEnabled?: boolean;
  canToggleAutoPassKong?: boolean;
  onToggleVoice?: () => void;
  onToggleBotTakeover?: (enabled: boolean) => void;
  onToggleAutoPassKong?: (enabled: boolean) => void;
  inviteUsers?: InviteDialogUser[];
  currentUserId?: number | null;
  inviteStatusesByUserId?: Record<number, SentInviteStatus>;
  pendingInvitePanel?: ReactNode;
  evaluationSession?: EvaluationSessionResponse | null;
  isEvaluationSubmitting?: boolean;
  isOwner?: boolean;
}

const LAST_DISCARD_SPOTLIGHT_LINGER_MS = 1500;
const READY_HAND_CALLOUT_LINGER_MS = 1000;

export function BattleScreen({
  viewModel,
  themeId,
  themeLabel,
  onCycleTheme,
  onTileSelect,
  onTileDoubleClick,
  onClaimCandidateSelect,
  onClaimCandidateActivate,
  onAction,
  onLeaveTable,
  onInvitePlayer,
  onCreateEvaluation,
  onRefreshEvaluation,
  onAddBot,
  onRemoveBot,
  onMinimumHuFanChange,
  onDealerRepeatChange,
  onDealerDoubleChange,
  onPlayerMultiplierSelectionChange,
  onQuickChat,
  onPointGesture,
  isBgmEnabled = false,
  onToggleBgm,
  isVoiceEnabled = true,
  isBotTakeoverEnabled = false,
  isAutoPassKongEnabled = false,
  canToggleAutoPassKong = false,
  onToggleVoice,
  onToggleBotTakeover,
  onToggleAutoPassKong,
  currentUserId = null,
  inviteUsers = [],
  inviteStatusesByUserId = {},
  pendingInvitePanel = null,
  evaluationSession = null,
  isEvaluationSubmitting = false,
  isOwner = true,
}: BattleScreenProps) {
  const [isSettlementPanelReady, setIsSettlementPanelReady] = useState(true);
  const [isDramaticRevealActive, setIsDramaticRevealActive] = useState(false);
  const [consumedActionEffect, setConsumedActionEffect] = useState(viewModel.actionEffect);
  const [returnedLastDiscardKey, setReturnedLastDiscardKey] = useState<string | null>(null);
  const [isSnakeActive, setIsSnakeActive] = useState(false);
  const [isInviteDialogOpen, setIsInviteDialogOpen] = useState(false);
  const [isEvaluationDialogOpen, setIsEvaluationDialogOpen] = useState(false);
  const [isLeaveConfirmOpen, setIsLeaveConfirmOpen] = useState(false);
  const [evaluationSubjectUserIds, setEvaluationSubjectUserIds] = useState<number[]>([]);
  const consumedActionEffectKeyRef = useRef<string | null>(viewModel.actionEffect?.key ?? null);
  const consumedActionEffectRef = useRef(viewModel.actionEffect);
  const playedActionEffectKeysRef = useRef<Set<string>>(new Set());
  const prevTurnActiveRef = useRef(false);
  const hasObservedNoResultRef = useRef(viewModel.result === null);
  const previousSettlementPageCountRef = useRef(getSettlementPageCount(viewModel.result));
  const playedDramaticRevealSettlementKeysRef = useRef<Set<string>>(new Set());
  const lastDiscardReturnTimerRef = useRef<number | null>(null);
  const trackedLastDiscardKeyRef = useRef<string | null>(null);
  const trackedLastDiscardStartedAtRef = useRef<number>(0);
  const trackedLastDiscardActionEffectKeyRef = useRef<string | null>(viewModel.actionEffect?.key ?? null);
  const preMatchActions = viewModel.actions.filter((action) => PRE_MATCH_ACTION_IDS.includes(action.id));
  const canInvitePlayers = Boolean(onInvitePlayer) && hasInviteableSeat(viewModel) && isOwner;
  const visiblePreMatchActions = viewModel.dealerSelection
    ? []
    : [
        {
          id: 'invite' as const,
          label: '邀请',
          enabled: canInvitePlayers,
          emphasis: 'medium' as const,
        },
        ...preMatchActions,
      ];
  const battleActions = viewModel.actions.filter((action) => !TABLE_ONLY_ACTION_IDS.includes(action.id));
  const occupiedSeatCount = viewModel.players.filter((player) => player.seatType !== 'bot').length;
  const shouldReturnLastDiscardToRiver =
    Boolean(viewModel.result) &&
    Boolean(viewModel.lastDiscard) &&
    (viewModel.result?.winType === 'draw' || viewModel.result?.winType === 'self_draw');
  const lastDiscardSpotlightKey = getLastDiscardSpotlightKey(viewModel);
  const shouldHideLastDiscardSpotlight =
    shouldReturnLastDiscardToRiver ||
    (lastDiscardSpotlightKey !== null && returnedLastDiscardKey === lastDiscardSpotlightKey);
  const visibleLastDiscard = shouldHideLastDiscardSpotlight ? null : viewModel.lastDiscard;
  const visibleLastDiscardSeat = shouldHideLastDiscardSpotlight ? null : viewModel.lastDiscardSeat;
  const shouldSkipEvaluationCinematicAnimations = viewModel.roomMode === 'evaluation';
  const visibleResult = isSettlementPanelReady ? viewModel.result : null;
  const visibleSettlementCenterCalloutLabel =
    !isSettlementPanelReady && !isDramaticRevealActive && viewModel.result?.winType === 'draw' ? '流局' : null;
  const visibleSettlementWinnerSeats =
    !isSettlementPanelReady && !isDramaticRevealActive && viewModel.result?.winType === 'discard'
      ? getSettlementWinnerSeats(viewModel.result)
      : [];
  const hasDramaticRevealResult =
    !shouldSkipEvaluationCinematicAnimations && shouldPlayDramaticReveal(viewModel.result);
  const settlementVisibilityKey = getSettlementVisibilityKey(viewModel.result);
  const settlementResetKey = getSettlementResetKey(viewModel);
  const settlementRevealKey = settlementResetKey;

  function handleAction(actionId: BattleActionId) {
    if (actionId === 'invite') {
      setIsInviteDialogOpen(true);
      return;
    }

    onAction(actionId);
  }

  function handleToggleEvaluationSubject(userId: number) {
    setEvaluationSubjectUserIds((current) => {
      if (current.includes(userId)) {
        return current.filter((candidate) => candidate !== userId);
      }
      if (current.length >= 3) {
        return current;
      }
      return [...current, userId];
    });
  }

  async function handleCreateEvaluation() {
    await onCreateEvaluation?.(evaluationSubjectUserIds);
    setIsEvaluationDialogOpen(false);
  }

  function handleConfirmLeaveTable() {
    setIsLeaveConfirmOpen(false);
    onLeaveTable();
  }

  const handleRevealComplete = useCallback(() => {
    setIsDramaticRevealActive(false);
    setIsSettlementPanelReady(true);
  }, []);

  useEffect(() => {
    consumedActionEffectRef.current = consumedActionEffect;
  }, [consumedActionEffect]);

  useEffect(() => {
    const actionEffects = viewModel.actionEffects?.length ? viewModel.actionEffects : [viewModel.actionEffect];

    for (const actionEffect of actionEffects) {
      if (!actionEffect?.key || playedActionEffectKeysRef.current.has(actionEffect.key)) {
        continue;
      }

      playedActionEffectKeysRef.current.add(actionEffect.key);
      if (!isVoiceEnabled) {
        continue;
      }

      if (actionEffect.calloutTone === 'hu') {
        playHuSound();
      } else if (actionEffect.calloutTone === 'ready_hand') {
        playReadyHandSound();
      } else if (actionEffect.calloutTone) {
        playClearComboSound();
      }
    }
  }, [
    viewModel.actionEffect,
    viewModel.actionEffects,
    isVoiceEnabled,
  ]);

  useEffect(() => {
    const localPlayer = viewModel.players.find((p) => p.isLocal);
    const isReadyHand = localPlayer?.isReadyHand ?? false;

    let turnActive: boolean;
    if (isReadyHand) {
      const hasKongCandidate = viewModel.claimCandidates.some((c) => c.actionId === 'kong');
      const hasHuPrompt = viewModel.promptCue?.actionIds?.includes('hu') ?? false;
      turnActive = hasKongCandidate || hasHuPrompt;
    } else {
      turnActive =
        viewModel.mode === 'my_turn' ||
        viewModel.claimCandidates.length > 0;
    }

    if (turnActive && !prevTurnActiveRef.current && isVoiceEnabled) {
      playItemPickUpSound();
    }

    prevTurnActiveRef.current = turnActive;
  }, [viewModel.mode, viewModel.claimCandidates, viewModel.players, viewModel.promptCue, isVoiceEnabled]);

  useEffect(() => {
    const nextActionEffect = viewModel.actionEffect;
    if (!nextActionEffect?.key) {
      setConsumedActionEffect(null);
      return;
    }

    const currentActionEffect = consumedActionEffectRef.current;
    if (
      currentActionEffect?.calloutTone === 'ready_hand' &&
      currentActionEffect.key.startsWith('optimistic-ready_hand:') &&
      nextActionEffect.calloutTone === 'ready_hand' &&
      nextActionEffect.seat === currentActionEffect.seat
    ) {
      return;
    }

    if (consumedActionEffectKeyRef.current === nextActionEffect.key) {
      return;
    }

    consumedActionEffectKeyRef.current = nextActionEffect.key;
    setConsumedActionEffect(nextActionEffect);
  }, [viewModel.actionEffect]);

  useEffect(() => {
    if (lastDiscardSpotlightKey === trackedLastDiscardKeyRef.current) {
      return;
    }

    trackedLastDiscardKeyRef.current = lastDiscardSpotlightKey;
    trackedLastDiscardStartedAtRef.current = lastDiscardSpotlightKey ? Date.now() : 0;
    trackedLastDiscardActionEffectKeyRef.current = viewModel.actionEffect?.key ?? null;
    setReturnedLastDiscardKey(null);
  }, [lastDiscardSpotlightKey, viewModel.actionEffect?.key]);

  useEffect(() => {
    if (lastDiscardReturnTimerRef.current !== null) {
      window.clearTimeout(lastDiscardReturnTimerRef.current);
      lastDiscardReturnTimerRef.current = null;
    }

    if (!lastDiscardSpotlightKey) {
      setReturnedLastDiscardKey(null);
      return undefined;
    }

    if (shouldReturnLastDiscardToRiver) {
      setReturnedLastDiscardKey(lastDiscardSpotlightKey);
      return undefined;
    }

    if (!viewModel.shouldAutoReturnLastDiscardToRiver) {
      return undefined;
    }

    if (shouldReturnDiscardImmediatelyForNextAction(viewModel.actionEffect, trackedLastDiscardActionEffectKeyRef.current)) {
      setReturnedLastDiscardKey(lastDiscardSpotlightKey);
      return undefined;
    }

    const elapsedMs = Math.max(0, Date.now() - trackedLastDiscardStartedAtRef.current);
    const spotlightLingerMs =
      viewModel.actionEffect?.calloutTone === 'ready_hand'
        ? LAST_DISCARD_SPOTLIGHT_LINGER_MS + READY_HAND_CALLOUT_LINGER_MS
        : LAST_DISCARD_SPOTLIGHT_LINGER_MS;
    const remainingMs = Math.max(0, spotlightLingerMs - elapsedMs);

    if (remainingMs === 0) {
      setReturnedLastDiscardKey(lastDiscardSpotlightKey);
      return undefined;
    }

    lastDiscardReturnTimerRef.current = window.setTimeout(() => {
      setReturnedLastDiscardKey((currentKey) =>
        currentKey === null || currentKey === lastDiscardSpotlightKey ? lastDiscardSpotlightKey : currentKey,
      );
      lastDiscardReturnTimerRef.current = null;
    }, remainingMs);

    return () => {
      if (lastDiscardReturnTimerRef.current !== null) {
        window.clearTimeout(lastDiscardReturnTimerRef.current);
        lastDiscardReturnTimerRef.current = null;
      }
    };
  }, [
    lastDiscardSpotlightKey,
    shouldReturnLastDiscardToRiver,
    viewModel.actionEffect?.calloutTone,
    viewModel.actionEffect?.key,
    viewModel.shouldAutoReturnLastDiscardToRiver,
  ]);

  useEffect(() => {
    function handleKeyDown(event: KeyboardEvent) {
      if (event.ctrlKey && event.shiftKey && event.key.toLowerCase() === 's') {
        event.preventDefault();
        setIsSnakeActive((prev) => !prev);
      }
    }

    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, []);

  useLayoutEffect(() => {
    if (!viewModel.result) {
      hasObservedNoResultRef.current = true;
      previousSettlementPageCountRef.current = 0;
      setIsSettlementPanelReady(true);
      setIsDramaticRevealActive(false);
      return undefined;
    }

    const isFirstSettlement = hasObservedNoResultRef.current;
    const settlementPageCount = getSettlementPageCount(viewModel.result);
    const hasNewPages = settlementPageCount > previousSettlementPageCountRef.current;
    hasObservedNoResultRef.current = false;
    previousSettlementPageCountRef.current = settlementPageCount;

    // For a win result (non-draw), delay the dramatic reveal until the "和" Kaiti animation completes.
    if (
      isFirstSettlement &&
      hasDramaticRevealResult &&
      !playedDramaticRevealSettlementKeysRef.current.has(settlementRevealKey)
    ) {
      setIsSettlementPanelReady(false);
      setIsDramaticRevealActive(false);
      const timer = window.setTimeout(() => {
        playedDramaticRevealSettlementKeysRef.current.add(settlementRevealKey);
        setIsDramaticRevealActive(true);
      }, SETTLEMENT_CALLOUT_LINGER_MS);
      return () => window.clearTimeout(timer);
    }

    const settlementPanelDelayMs = getSettlementPanelDelayMs(
      viewModel.result.winType,
      isFirstSettlement,
      settlementPageCount,
      hasNewPages,
    );

    if (settlementPanelDelayMs <= 0) {
      setIsSettlementPanelReady(true);
      return undefined;
    }

    setIsSettlementPanelReady(false);
    const timer = window.setTimeout(() => {
      setIsSettlementPanelReady(true);
    }, settlementPanelDelayMs);

    return () => window.clearTimeout(timer);
  }, [settlementRevealKey, settlementVisibilityKey, viewModel.result?.winType]);

  return (
    <main className="battle-screen">
      <div className="battle-shell">
        <div className="battle-stage">
          <div className="battle-stage__table-wrap">
            <TableStage
              discards={viewModel.discards}
              discardIsTsumogiri={viewModel.discardIsTsumogiri}
              selectedTileCode={viewModel.selectedTileCode}
              activeSeat={viewModel.activePlayerSeat}
              actionIndicatorSeat={viewModel.actionIndicatorSeat}
              shouldDebounceWaitingStatus={viewModel.shouldDebounceCenterWaiting ?? false}
              lastDiscard={visibleLastDiscard}
              lastDiscardSeat={visibleLastDiscardSeat}
              settlementWinnerSeat={viewModel.result?.winnerSeat ?? null}
              settlementWinnerSeats={visibleSettlementWinnerSeats}
              settlementWinType={viewModel.result?.winType ?? null}
              settlementWinTypeLabel={viewModel.result?.winTypeLabel ?? null}
              centerStatusText={viewModel.centerStatusText}
              remainingTileCount={viewModel.remainingTileCount}
              promptText={viewModel.promptText}
              promptCue={viewModel.promptCue}
              dealerSelection={shouldSkipEvaluationCinematicAnimations ? null : viewModel.dealerSelection}
              deadlineAt={viewModel.deadlineAt}
              serverNowOffsetMs={viewModel.serverNowOffsetMs}
              actionEffect={consumedActionEffect}
              quickChatEvent={viewModel.quickChatEvent}
              systemBroadcastEvent={viewModel.systemBroadcastEvent}
              players={viewModel.players}
              settlementCenterCalloutLabel={visibleSettlementCenterCalloutLabel}
              tableCode={viewModel.tableCode}
              roundLabel={viewModel.roundLabel}
              phaseLabel={viewModel.phaseLabel}
              occupiedSeatCount={occupiedSeatCount}
              seatCapacity={4}
              preMatchActions={viewModel.waitingControls ? visiblePreMatchActions : []}
              isWaitingForMatchStart={Boolean(viewModel.waitingControls)}
              botCount={viewModel.dealerSelection ? 0 : viewModel.waitingControls?.botCount ?? 0}
              canAddBot={!viewModel.dealerSelection && (viewModel.waitingControls?.canAddBot ?? false)}
              canRemoveBot={!viewModel.dealerSelection && (viewModel.waitingControls?.canRemoveBot ?? false)}
              minimumHuFan={viewModel.tableSettings.minimumHuFan}
              canDecreaseMinimumHuFan={
                !viewModel.dealerSelection && (viewModel.waitingControls?.canDecreaseMinimumHuFan ?? false)
              }
              canIncreaseMinimumHuFan={
                !viewModel.dealerSelection && (viewModel.waitingControls?.canIncreaseMinimumHuFan ?? false)
              }
              dealerRepeatEnabled={viewModel.tableSettings.dealerRepeatEnabled}
              dealerDoubleEnabled={viewModel.tableSettings.dealerDoubleEnabled}
              playerMultiplierSelectionEnabled={viewModel.tableSettings.playerMultiplierSelectionEnabled}
              canToggleDealerRepeat={
                !viewModel.dealerSelection && (viewModel.waitingControls?.canToggleDealerRepeat ?? false)
              }
              canToggleDealerDouble={
                !viewModel.dealerSelection && (viewModel.waitingControls?.canToggleDealerDouble ?? false)
              }
              canTogglePlayerMultiplierSelection={
                !viewModel.dealerSelection &&
                (viewModel.waitingControls?.canTogglePlayerMultiplierSelection ?? false)
              }
              canLeaveTable={viewModel.canLeaveTable}
              themeId={themeId}
              themeLabel={themeLabel}
              onLeaveTable={() => setIsLeaveConfirmOpen(true)}
              onOpenInviteDialog={onInvitePlayer ? () => setIsInviteDialogOpen(true) : undefined}
              onCycleTheme={onCycleTheme}
              onAction={handleAction}
              onAddBot={onAddBot}
              onRemoveBot={onRemoveBot}
              onMinimumHuFanChange={onMinimumHuFanChange}
              onDealerRepeatChange={onDealerRepeatChange}
              onDealerDoubleChange={onDealerDoubleChange}
              onPlayerMultiplierSelectionChange={onPlayerMultiplierSelectionChange}
              onQuickChat={onQuickChat}
              onPointGesture={onPointGesture}
              isBgmEnabled={isBgmEnabled}
              onToggleBgm={onToggleBgm}
              isVoiceEnabled={isVoiceEnabled}
              onToggleVoice={onToggleVoice}
              isBotTakeoverEnabled={isBotTakeoverEnabled}
              onToggleBotTakeover={onToggleBotTakeover}
              onOpenEvaluationDialog={onCreateEvaluation ? () => setIsEvaluationDialogOpen(true) : undefined}
              isPlaying={viewModel.mode === 'watching' || viewModel.mode === 'my_turn'}
              extendedWithExtra={viewModel.extendedWithExtra}
            >
              <BottomActionDock
                hand={viewModel.localHand}
                selectedTileCode={viewModel.selectedTileCode}
                handInsight={viewModel.handInsight}
                claimCandidates={viewModel.claimCandidates}
                actions={isBotTakeoverEnabled ? [] : battleActions}
                isElevated={viewModel.isActionDockElevated}
                isWaitingForMatchStart={Boolean(viewModel.waitingControls)}
                isHandInteractionDisabled={isBotTakeoverEnabled}
                isBotTakeoverEnabled={isBotTakeoverEnabled}
                canToggleBotTakeover={isBotTakeoverEnabled && Boolean(onToggleBotTakeover)}
                isAutoPassKongEnabled={isAutoPassKongEnabled}
                canToggleAutoPassKong={canToggleAutoPassKong}
                promptCue={viewModel.promptCue}
                deadlineAt={viewModel.deadlineAt}
                discards={viewModel.discards}
                players={viewModel.players}
                onTileSelect={onTileSelect}
                onTileDoubleClick={onTileDoubleClick}
                onClaimCandidateSelect={onClaimCandidateSelect}
                onClaimCandidateActivate={onClaimCandidateActivate}
                onAction={handleAction}
                onToggleBotTakeover={onToggleBotTakeover}
                onToggleAutoPassKong={onToggleAutoPassKong}
              />
            </TableStage>
          </div>
          <PlayerInviteDialog
            isOpen={isInviteDialogOpen}
            currentUserId={currentUserId}
            users={inviteUsers}
            canInvitePlayers={canInvitePlayers}
            inviteStatusesByUserId={inviteStatusesByUserId}
            onClose={() => setIsInviteDialogOpen(false)}
            onInvite={(userId) => onInvitePlayer?.(userId)}
          />
          <EvaluationDialog
            isOpen={isEvaluationDialogOpen}
            currentUserId={currentUserId}
            users={inviteUsers}
            selectedUserIds={evaluationSubjectUserIds}
            isSubmitting={isEvaluationSubmitting}
            onToggleSubject={handleToggleEvaluationSubject}
            onStart={handleCreateEvaluation}
            onClose={() => setIsEvaluationDialogOpen(false)}
          />
          <EvaluationPanel
            session={evaluationSession}
            onRefresh={onRefreshEvaluation}
          />
          <LeaveTableConfirmDialog
            isOpen={isLeaveConfirmOpen}
            tableCode={viewModel.tableCode}
            onCancel={() => setIsLeaveConfirmOpen(false)}
            onConfirm={handleConfirmLeaveTable}
          />
          {pendingInvitePanel}
          {isSnakeActive && <SnakeOverlay onGameOver={() => setTimeout(() => setIsSnakeActive(false), 2000)} />}
          {visibleResult ? (
            <ResultOverlay
              result={visibleResult}
              settlementKey={settlementResetKey}
              settlementHands={viewModel.settlementHands}
              players={viewModel.players}
              serverNowOffsetMs={viewModel.serverNowOffsetMs}
              onAction={onAction}
            />
          ) : null}
          {isDramaticRevealActive && hasDramaticRevealResult && viewModel.result && (
            <DramaticRevealOverlay
              result={viewModel.result}
              onComplete={handleRevealComplete}
            />
          )}
        </div>
      </div>
    </main>
  );
}

const PRE_MATCH_ACTION_IDS: BattleActionId[] = ['start_match'];
const HIDDEN_TABLE_ACTION_IDS: BattleActionId[] = ['start_next_round'];
const TABLE_ONLY_ACTION_IDS: BattleActionId[] = ['invite', ...PRE_MATCH_ACTION_IDS, ...HIDDEN_TABLE_ACTION_IDS];

function hasInviteableSeat(viewModel: BattleViewModel) {
  const occupiedSeats = viewModel.waitingControls?.occupiedSeats ?? viewModel.players.length;
  if (occupiedSeats < 4) {
    return true;
  }

  return viewModel.players.some((player) => player.seatType === 'bot');
}

function getLastDiscardSpotlightKey(viewModel: BattleViewModel) {
  if (!viewModel.lastDiscard || !viewModel.lastDiscardSeat) {
    return null;
  }

  const discardCount = viewModel.discards[viewModel.lastDiscardSeat]?.length ?? 0;
  return `${viewModel.lastDiscardSeat}:${viewModel.lastDiscard}:${discardCount}`;
}

function getSettlementPanelDelayMs(
  winType: string | null,
  hasObservedNoResult: boolean,
  settlementPageCount: number,
  hasNewSettlementPages: boolean,
) {
  if (winType === 'draw' || winType === 'discard' || winType === 'self_draw') {
    if (winType === 'discard' && hasNewSettlementPages && settlementPageCount > 1) {
      return SETTLEMENT_CALLOUT_LINGER_MS;
    }

    return hasObservedNoResult ? SETTLEMENT_CALLOUT_LINGER_MS : 0;
  }

  return 0;
}

function shouldPlayDramaticReveal(result: BattleViewModel['result']) {
  if (!result || (result.winType !== 'discard' && result.winType !== 'self_draw')) {
    return false;
  }

  return getSettlementWinnerSeats(result).length > 0;
}

function getSettlementPageCount(result: BattleViewModel['result']) {
  if (!result) {
    return 0;
  }

  return Array.isArray(result.pages) && result.pages.length > 0 ? result.pages.length : 1;
}

function getSettlementWinnerSeats(result: BattleViewModel['result']) {
  if (!result) {
    return [];
  }

  if (Array.isArray(result.pages) && result.pages.length > 0) {
    return Array.from(
      new Set(
        result.pages
          .map((page) => page.winnerSeat)
          .filter((seat): seat is NonNullable<typeof result.winnerSeat> => seat !== null),
      ),
    );
  }

  return result.winnerSeat ? [result.winnerSeat] : [];
}

function shouldReturnDiscardImmediatelyForNextAction(
  actionEffect: BattleViewModel['actionEffect'],
  trackedDiscardActionEffectKey: string | null,
) {
  if (!actionEffect?.key || actionEffect.key === trackedDiscardActionEffectKey) {
    return false;
  }

  return actionEffect.emphasis === 'draw' || actionEffect.emphasis === 'kong' || actionEffect.emphasis === 'system';
}

function getSettlementVisibilityKey(result: BattleViewModel['result']) {
  if (!result) {
    return null;
  }

  return JSON.stringify({
    title: result.title,
    summary: result.summary,
    fanTotal: result.fanTotal,
    winnerSeat: result.winnerSeat,
    discarderSeat: result.discarderSeat,
    winType: result.winType,
    winTypeLabel: result.winTypeLabel,
    provisional: result.provisional,
    flowerCount: result.flowerCount,
    fanBreakdown: result.fanBreakdown,
    pages: result.pages,
    seats: result.seats,
  });
}

function getSettlementResetKey(viewModel: BattleViewModel) {
  const result = viewModel.result;
  if (!result) {
    return 'no-result';
  }

  return JSON.stringify({
    tableCode: viewModel.tableCode,
    roundId: result.roundId ?? null,
    roundLabel: result.roundId ? null : viewModel.roundLabel,
    title: result.title,
    winType: result.winType,
    winnerSeat: result.winnerSeat,
    discarderSeat: result.discarderSeat,
    pages: result.pages?.map((page) => ({
      winType: page.winType,
      winnerSeat: page.winnerSeat,
      discarderSeat: page.discarderSeat,
    })) ?? null,
  });
}
