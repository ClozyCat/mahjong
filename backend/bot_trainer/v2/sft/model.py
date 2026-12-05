from __future__ import annotations

from typing import NamedTuple

try:
    import torch
    import torch.nn.functional as F
    from torch import nn
except ModuleNotFoundError:  # pragma: no cover
    torch = None
    nn = None


class MissingTorchError(RuntimeError):
    pass


class ModelConfig(NamedTuple):
    tile_plane_count: int = 24
    scalar_feature_count: int = 18
    discard_sequence_length: int = 32
    discard_event_feature_count: int = 40
    channels: int = 96
    arch_version: int = 3
    transformer_d_model: int = 192
    transformer_layers: int = 3
    transformer_heads: int = 6

    @classmethod
    def v4_default(cls) -> "ModelConfig":
        return cls(
            tile_plane_count=34,
            scalar_feature_count=26,
            discard_sequence_length=128,
            discard_event_feature_count=48,
            channels=160,
            arch_version=4,
            transformer_d_model=192,
            transformer_layers=3,
            transformer_heads=6,
        )

    @classmethod
    def from_dict(cls, value: dict[str, object]) -> "ModelConfig":
        tile_planes = int(value.get("tile_plane_count", 24))
        default_arch = 4 if tile_planes >= 34 else 3
        return cls(
            tile_plane_count=tile_planes,
            scalar_feature_count=int(value.get("scalar_feature_count", 26 if default_arch >= 4 else 18)),
            discard_sequence_length=int(
                value.get("discard_sequence_length", 128 if default_arch >= 4 else 32)
            ),
            discard_event_feature_count=int(
                value.get("discard_event_feature_count", 48 if default_arch >= 4 else 40)
            ),
            channels=int(value.get("channels", 160 if default_arch >= 4 else 96)),
            arch_version=int(value.get("arch_version", default_arch)),
            transformer_d_model=int(value.get("transformer_d_model", 192)),
            transformer_layers=int(value.get("transformer_layers", 3)),
            transformer_heads=int(value.get("transformer_heads", 6)),
        )

    def to_dict(self) -> dict[str, int]:
        out = {
            "tile_plane_count": self.tile_plane_count,
            "scalar_feature_count": self.scalar_feature_count,
            "discard_sequence_length": self.discard_sequence_length,
            "discard_event_feature_count": self.discard_event_feature_count,
            "channels": self.channels,
        }
        if self.arch_version >= 4:
            out["arch_version"] = self.arch_version
            out["transformer_d_model"] = self.transformer_d_model
            out["transformer_layers"] = self.transformer_layers
            out["transformer_heads"] = self.transformer_heads
        return out


if nn is not None:

    class ResidualConvBlock(nn.Module):
        def __init__(self, channels: int) -> None:
            super().__init__()
            self.net = nn.Sequential(
                nn.Conv1d(channels, channels, kernel_size=3, padding=1),
                nn.SiLU(),
                nn.Conv1d(channels, channels, kernel_size=3, padding=1),
            )
            self.norm = nn.GroupNorm(1, channels)

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            return F.silu(self.norm(self.net(x)) + x)


    class ResidualPointwiseBlock(nn.Module):
        """1x1 residual block for honor tiles (no bogus spatial adjacency between winds/dragons)."""

        def __init__(self, channels: int) -> None:
            super().__init__()
            self.net = nn.Sequential(
                nn.Conv1d(channels, channels, kernel_size=1),
                nn.SiLU(),
                nn.Conv1d(channels, channels, kernel_size=1),
            )
            self.norm = nn.GroupNorm(1, channels)

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            return F.silu(self.norm(self.net(x)) + x)


    class GroupAttention(nn.Module):
        def __init__(self, channels: int, num_heads: int = 4) -> None:
            super().__init__()
            self.norm = nn.LayerNorm(channels)
            self.attn = nn.MultiheadAttention(channels, num_heads, batch_first=True)

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            normed = self.norm(x)
            attended, _ = self.attn(normed, normed, normed, need_weights=False)
            return x + attended


    class CrossSuitRankFusion(nn.Module):
        """Fuses identical ranks (1..9) across Wan/Tiao/Bing for Guobiao multi-suit fans
        (e.g. Mixed Triple Chow, Mixed Straight, Mixed Shifted Chows/Pungs)."""

        def __init__(self, channels: int) -> None:
            super().__init__()
            self.norm = nn.LayerNorm(channels * 3)
            self.mlp = nn.Sequential(
                nn.Linear(channels * 3, channels),
                nn.SiLU(),
                nn.Linear(channels, channels * 3),
            )

        def forward(self, suit_maps: list[torch.Tensor]) -> list[torch.Tensor]:
            # Each suit_map is [B, C, 9] -> stack to [B, 9, 3*C]
            stacked = torch.cat([m.transpose(1, 2) for m in suit_maps], dim=-1)
            fused = stacked + self.mlp(self.norm(stacked))
            c = suit_maps[0].size(1)
            return [
                fused[:, :, 0:c].transpose(1, 2),
                fused[:, :, c : 2 * c].transpose(1, 2),
                fused[:, :, 2 * c : 3 * c].transpose(1, 2),
            ]


    class SuitFusionTileEncoder(nn.Module):
        """Preserves full [B, C, 34] per-tile spatial features AND produces a global [B, E] summary."""

        def __init__(
            self,
            tile_plane_count: int,
            embedding_size: int = 256,
            channels: int = 96,
            use_attention: bool = True,
            shared_backbone: nn.Module | None = None,
            shared_honor_backbone: nn.Module | None = None,
        ) -> None:
            super().__init__()
            self.channels = channels
            self.embedding_size = embedding_size
            self.use_attention = use_attention

            if shared_backbone is not None:
                self.suit_stem = shared_backbone
            else:
                self.suit_stem = nn.Sequential(
                    nn.Conv1d(tile_plane_count, channels, kernel_size=3, padding=1),
                    nn.SiLU(),
                    ResidualConvBlock(channels),
                )
            if shared_honor_backbone is not None:
                self.honor_stem = shared_honor_backbone
            else:
                self.honor_stem = nn.Sequential(
                    nn.Conv1d(tile_plane_count, channels, kernel_size=1),
                    nn.SiLU(),
                    ResidualPointwiseBlock(channels),
                )

            self.suit_residuals = nn.ModuleList([ResidualConvBlock(channels) for _ in range(2)])
            self.cross_suit_fusion = CrossSuitRankFusion(channels)
            self.honor_residual = ResidualPointwiseBlock(channels)
            self.honor_attention = GroupAttention(channels, num_heads=4)
            self.tile_pos_embed = nn.Parameter(torch.zeros(1, channels, 34))

            if use_attention:
                self.group_attention = GroupAttention(channels * 2, num_heads=4)

            self.fusion = nn.Sequential(
                nn.Linear(channels * 8, channels * 3),
                nn.SiLU(),
                nn.LayerNorm(channels * 3),
                nn.Linear(channels * 3, embedding_size),
                nn.SiLU(),
                nn.LayerNorm(embedding_size),
            )

        def forward_with_map(self, tile_planes: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
            suit_maps: list[torch.Tensor] = []
            for start in (0, 9, 18):
                x = self.suit_stem(tile_planes[:, :, start : start + 9])
                for block in self.suit_residuals:
                    x = block(x)
                suit_maps.append(x)
            suit_maps = self.cross_suit_fusion(suit_maps)

            h = self.honor_stem(tile_planes[:, :, 27:34])
            h = self.honor_residual(h)
            h = self.honor_attention(h.transpose(1, 2)).transpose(1, 2)

            tile_map = torch.cat([*suit_maps, h], dim=2) + self.tile_pos_embed

            group_summaries = [
                torch.cat([m.mean(dim=-1), m.amax(dim=-1)], dim=1)
                for m in (*suit_maps, h)
            ]
            if self.use_attention:
                group_stack = torch.stack(group_summaries, dim=1)
                group_stack = self.group_attention(group_stack)
                combined = group_stack.reshape(group_stack.size(0), -1)
            else:
                combined = torch.cat(group_summaries, dim=1)

            global_embedding = self.fusion(combined)
            return global_embedding, tile_map

        def forward(self, tile_planes: torch.Tensor) -> torch.Tensor:
            global_embedding, _ = self.forward_with_map(tile_planes)
            return global_embedding


    class GRUDiscardSequenceEncoder(nn.Module):
        def __init__(
            self,
            event_feature_count: int,
            embedding_size: int = 192,
            hidden_size: int = 96,
            num_layers: int = 1,
        ) -> None:
            super().__init__()
            self.event_projection = nn.Sequential(
                nn.Linear(event_feature_count, hidden_size),
                nn.SiLU(),
                nn.LayerNorm(hidden_size),
            )
            self.gru = nn.GRU(
                hidden_size,
                hidden_size,
                num_layers=num_layers,
                batch_first=True,
            )
            self.output = nn.Sequential(
                nn.Linear(hidden_size, embedding_size),
                nn.SiLU(),
                nn.LayerNorm(embedding_size),
            )

        def forward(self, discard_sequence: torch.Tensor) -> torch.Tensor:
            projected = self.event_projection(discard_sequence)
            _, hidden = self.gru(projected)
            return self.output(hidden[-1])


    class HeadMLP(nn.Module):
        def __init__(self, input_size: int, output_size: int, hidden_size: int = 128) -> None:
            super().__init__()
            self.net = nn.Sequential(
                nn.Linear(input_size, hidden_size),
                nn.SiLU(),
                nn.Linear(hidden_size, output_size),
            )

        def forward(self, x: torch.Tensor) -> torch.Tensor:
            return self.net(x)


    class SpatialTileHead(nn.Module):
        """Scores each of the 34 tile slots by combining per-tile features with global context."""

        def __init__(
            self,
            tile_channels: int,
            context_size: int,
            out_channels: int = 1,
        ) -> None:
            super().__init__()
            self.context_proj = nn.Linear(context_size, tile_channels)
            self.tile_conv = nn.Sequential(
                nn.Conv1d(tile_channels * 2, tile_channels, kernel_size=1),
                nn.SiLU(),
                nn.GroupNorm(1, tile_channels),
                nn.Conv1d(tile_channels, out_channels, kernel_size=1),
            )

        def forward(self, tile_map: torch.Tensor, context: torch.Tensor) -> torch.Tensor:
            ctx = self.context_proj(context).unsqueeze(-1).expand(-1, -1, tile_map.size(2))
            fused = torch.cat([tile_map, ctx], dim=1)
            return self.tile_conv(fused)


    class OpponentModelingHead(nn.Module):
        def __init__(
            self,
            context_size: int,
            tile_channels: int = 96,
            num_opponents: int = 3,
        ) -> None:
            super().__init__()
            self.num_opponents = num_opponents
            self.tenpai_head = HeadMLP(context_size, num_opponents, hidden_size=128)
            self.risk_spatial_head = SpatialTileHead(
                tile_channels=tile_channels,
                context_size=context_size,
                out_channels=num_opponents,
            )

        def forward(
            self,
            risk_context: torch.Tensor,
            risk_tile_map: torch.Tensor,
        ) -> dict[str, torch.Tensor]:
            tenpai_logits = self.tenpai_head(risk_context)
            risk_logits = self.risk_spatial_head(risk_tile_map, risk_context)
            return {
                "opponent_tenpai_logits": tenpai_logits,
                "opponent_risk_logits": risk_logits,
            }


    class LightweightActor(nn.Module):
        """Single spatial-aware actor model: local features -> all heads."""

        ONNX_OUTPUT_NAMES = [
            "discard_logits",
            "claim_logits",
            "self_kong_logits",
            "hu_logits",
            "value_for_risk",
            "fan_value",
            "qualifying_fan_value",
            "opponent_tenpai_logits",
            "opponent_risk_logits",
        ]

        TRAINING_ONLY_HEADS = {"value", "score_bucket_logits", "fan_family_logits"}

        def __init__(self, config: ModelConfig) -> None:
            super().__init__()
            self.config = config
            self.tile_plane_count = config.tile_plane_count
            self.scalar_feature_count = config.scalar_feature_count
            self.discard_sequence_length = config.discard_sequence_length
            self.discard_event_feature_count = config.discard_event_feature_count
            channels = config.channels

            shared_suit_stem = self._make_shared_suit_stem(config.tile_plane_count, channels)
            shared_honor_stem = self._make_shared_honor_stem(config.tile_plane_count, channels)
            self.policy_tile_encoder = SuitFusionTileEncoder(
                config.tile_plane_count,
                embedding_size=256,
                channels=channels,
                use_attention=True,
                shared_backbone=shared_suit_stem,
                shared_honor_backbone=shared_honor_stem,
            )
            self.risk_tile_encoder = SuitFusionTileEncoder(
                config.tile_plane_count,
                embedding_size=256,
                channels=channels,
                use_attention=True,
                shared_backbone=shared_suit_stem,
                shared_honor_backbone=shared_honor_stem,
            )
            self.scalar_encoder = nn.Sequential(
                nn.Linear(config.scalar_feature_count, 96),
                nn.SiLU(),
                nn.LayerNorm(96),
            )
            self.discard_sequence_encoder = GRUDiscardSequenceEncoder(
                config.discard_event_feature_count,
                embedding_size=192,
                hidden_size=96,
            )

            combined_size = 256 + 96 + 192
            self.policy_trunk = self._make_trunk(combined_size, 384, 256)
            self.risk_trunk = self._make_trunk(combined_size, 320, 256)

            self.discard_head = SpatialTileHead(
                tile_channels=channels,
                context_size=256,
                out_channels=1,
            )
            self.claim_head = HeadMLP(256, 7, hidden_size=128)
            self.self_kong_head = HeadMLP(256, 3, hidden_size=96)
            self.hu_head = HeadMLP(256, 2, hidden_size=96)
            self.fan_head = HeadMLP(256, 1, hidden_size=128)
            self.qualifying_fan_head = HeadMLP(256, 1, hidden_size=128)
            self.opponent_modeling = OpponentModelingHead(
                context_size=256,
                tile_channels=channels,
                num_opponents=3,
            )

            self.value_head = HeadMLP(256, 1, hidden_size=128)
            self.score_bucket_head = HeadMLP(256, 5, hidden_size=128)
            self.fan_family_head = HeadMLP(256, 8, hidden_size=128)

        @staticmethod
        def _make_shared_suit_stem(
            tile_plane_count: int,
            channels: int = 96,
        ) -> nn.Sequential:
            return nn.Sequential(
                nn.Conv1d(tile_plane_count, channels, kernel_size=3, padding=1),
                nn.SiLU(),
                ResidualConvBlock(channels),
            )

        @staticmethod
        def _make_shared_honor_stem(
            tile_plane_count: int,
            channels: int = 96,
        ) -> nn.Sequential:
            return nn.Sequential(
                nn.Conv1d(tile_plane_count, channels, kernel_size=1),
                nn.SiLU(),
                ResidualPointwiseBlock(channels),
            )

        @staticmethod
        def _make_trunk(
            input_size: int,
            hidden_size: int,
            output_size: int,
        ) -> nn.Sequential:
            return nn.Sequential(
                nn.Linear(input_size, hidden_size),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(hidden_size),
                nn.Linear(hidden_size, output_size),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(output_size),
            )

        def forward(
            self,
            tile_planes: torch.Tensor,
            scalar_features: torch.Tensor,
            discard_sequence: torch.Tensor,
        ) -> dict[str, torch.Tensor]:
            scalar_embedding = self.scalar_encoder(scalar_features)
            sequence_embedding = self.discard_sequence_encoder(discard_sequence)

            policy_global, policy_tile_map = self.policy_tile_encoder.forward_with_map(tile_planes)
            risk_global, risk_tile_map = self.risk_tile_encoder.forward_with_map(tile_planes)

            policy_features = torch.cat(
                [policy_global, scalar_embedding, sequence_embedding],
                dim=1,
            )
            risk_features = torch.cat(
                [risk_global, scalar_embedding, sequence_embedding],
                dim=1,
            )

            policy_hidden = self.policy_trunk(policy_features)
            risk_hidden = self.risk_trunk(risk_features)
            opponent_outputs = self.opponent_modeling(risk_hidden, risk_tile_map)
            value = self.value_head(policy_hidden)
            discard_logits = self.discard_head(policy_tile_map, policy_hidden).squeeze(1)

            return {
                "discard_logits": discard_logits,
                "claim_logits": self.claim_head(policy_hidden),
                "self_kong_logits": self.self_kong_head(policy_hidden),
                "hu_logits": self.hu_head(policy_hidden),
                "value_for_risk": value,
                "fan_value": self.fan_head(policy_hidden),
                "qualifying_fan_value": self.qualifying_fan_head(policy_hidden),
                "value": value,
                "score_bucket_logits": self.score_bucket_head(policy_hidden),
                "fan_family_logits": self.fan_family_head(policy_hidden),
                **opponent_outputs,
            }

    class PreLNTransformerBlock(nn.Module):
        """SDPA-accelerated, ONNX-clean Pre-LN Transformer encoder block."""

        def __init__(
            self,
            d_model: int,
            num_heads: int,
            dim_feedforward: int = 512,
            dropout: float = 0.05,
        ) -> None:
            super().__init__()
            self.d_model = d_model
            self.num_heads = num_heads
            self.head_dim = d_model // num_heads
            self.dropout = dropout
            self.norm1 = nn.LayerNorm(d_model)
            self.qkv_proj = nn.Linear(d_model, d_model * 3)
            self.out_proj = nn.Linear(d_model, d_model)
            self.out_drop = nn.Dropout(dropout)
            self.norm2 = nn.LayerNorm(d_model)
            self.ffn = nn.Sequential(
                nn.Linear(d_model, dim_feedforward),
                nn.SiLU(),
                nn.Dropout(dropout),
                nn.Linear(dim_feedforward, d_model),
                nn.Dropout(dropout),
            )

        def forward(self, x: torch.Tensor, attn_bias: torch.Tensor) -> torch.Tensor:
            bsz, seq_len, _ = x.shape
            normed = self.norm1(x)
            qkv = self.qkv_proj(normed).view(bsz, seq_len, 3, self.num_heads, self.head_dim)
            q, k, v = qkv.unbind(dim=2)
            q = q.transpose(1, 2)  # [B, H, L, D]
            k = k.transpose(1, 2)
            v = v.transpose(1, 2)
            attended = F.scaled_dot_product_attention(
                q,
                k,
                v,
                attn_mask=attn_bias.to(dtype=q.dtype),
                dropout_p=self.dropout if self.training else 0.0,
            )
            attended = attended.transpose(1, 2).reshape(bsz, seq_len, self.d_model)
            x = x + self.out_drop(self.out_proj(attended))
            x = x + self.ffn(self.norm2(x))
            return x

    class EventTransformerEncoder(nn.Module):
        """Encodes full-hand 128-event Guobiao timeline (hand-cut, tsumogiri, melds, kongs)."""

        def __init__(
            self,
            event_feature_count: int = 48,
            sequence_length: int = 128,
            d_model: int = 192,
            num_heads: int = 6,
            num_layers: int = 3,
            embedding_size: int = 256,
        ) -> None:
            super().__init__()
            self.sequence_length = sequence_length
            self.num_heads = num_heads
            self.input_proj = nn.Sequential(
                nn.Linear(event_feature_count, d_model),
                nn.SiLU(),
                nn.LayerNorm(d_model),
            )
            self.pos_embed = nn.Parameter(torch.zeros(1, sequence_length + 1, d_model))
            self.cls_token = nn.Parameter(torch.zeros(1, 1, d_model))
            nn.init.normal_(self.pos_embed, std=0.02)
            nn.init.normal_(self.cls_token, std=0.02)

            self.layers = nn.ModuleList(
                [
                    PreLNTransformerBlock(
                        d_model=d_model,
                        num_heads=num_heads,
                        dim_feedforward=d_model * 3,
                        dropout=0.05,
                    )
                    for _ in range(num_layers)
                ]
            )
            self.final_norm = nn.LayerNorm(d_model)
            self.output = nn.Sequential(
                nn.Linear(d_model * 2, embedding_size),
                nn.SiLU(),
                nn.LayerNorm(embedding_size),
            )

        def forward(self, event_sequence: torch.Tensor) -> torch.Tensor:
            bsz, seq_len, _ = event_sequence.shape
            # Last channel (index 47) is the active-event flag (1.0 active, 0.0 left padding).
            active = event_sequence[:, :, -1].clamp(0.0, 1.0)
            tokens = self.input_proj(event_sequence) * active.unsqueeze(-1)
            cls = self.cls_token.expand(bsz, 1, -1)
            x = torch.cat([tokens, cls], dim=1) + self.pos_embed[:, : seq_len + 1, :]

            # Broadcastable additive mask [B, 1, 1, L+1] for fused SDPA; cls token is always visible.
            ones = torch.ones((bsz, 1), dtype=active.dtype, device=active.device)
            key_valid = torch.cat([active, ones], dim=1)  # [B, L+1]
            attn_bias = ((1.0 - key_valid) * -1e4).unsqueeze(1).unsqueeze(2)  # [B, 1, 1, L+1]

            for layer in self.layers:
                x = layer(x, attn_bias)
            x = self.final_norm(x)
            cls_out = x[:, -1, :]
            latest_event_out = x[:, -2, :] * active[:, -1:].clamp(0.0, 1.0)
            return self.output(torch.cat([cls_out, latest_event_out], dim=1))

    class SuitFusionTileEncoderV4(nn.Module):
        """High-capacity 34-tile encoder with deep suit residuals, 2x cross-suit rank fusion,
        and 2x full 34-tile multi-head self-attention."""

        def __init__(
            self,
            tile_plane_count: int = 34,
            embedding_size: int = 384,
            channels: int = 160,
        ) -> None:
            super().__init__()
            self.channels = channels
            self.embedding_size = embedding_size
            self.suit_stem = nn.Sequential(
                nn.Conv1d(tile_plane_count, channels, kernel_size=3, padding=1),
                nn.SiLU(),
                ResidualConvBlock(channels),
            )
            self.suit_block1 = nn.ModuleList([ResidualConvBlock(channels) for _ in range(2)])
            self.cross_suit_fusion1 = CrossSuitRankFusion(channels)
            self.suit_block2 = nn.ModuleList([ResidualConvBlock(channels) for _ in range(2)])
            self.cross_suit_fusion2 = CrossSuitRankFusion(channels)

            self.honor_stem = nn.Sequential(
                nn.Conv1d(tile_plane_count, channels, kernel_size=1),
                nn.SiLU(),
                ResidualPointwiseBlock(channels),
                ResidualPointwiseBlock(channels),
            )
            self.tile_pos_embed = nn.Parameter(torch.zeros(1, channels, 34))
            nn.init.normal_(self.tile_pos_embed, std=0.02)

            self.tile_attn1 = GroupAttention(channels, num_heads=8)
            self.tile_attn2 = GroupAttention(channels, num_heads=8)

            self.fusion = nn.Sequential(
                nn.Linear(channels * 8, channels * 3),
                nn.SiLU(),
                nn.LayerNorm(channels * 3),
                nn.Linear(channels * 3, embedding_size),
                nn.SiLU(),
                nn.LayerNorm(embedding_size),
            )

        def forward_with_map(self, tile_planes: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
            suit_maps: list[torch.Tensor] = []
            for start in (0, 9, 18):
                x = self.suit_stem(tile_planes[:, :, start : start + 9])
                for block in self.suit_block1:
                    x = block(x)
                suit_maps.append(x)
            suit_maps = self.cross_suit_fusion1(suit_maps)
            refined_suits: list[torch.Tensor] = []
            for m in suit_maps:
                for block in self.suit_block2:
                    m = block(m)
                refined_suits.append(m)
            suit_maps = self.cross_suit_fusion2(refined_suits)

            h = self.honor_stem(tile_planes[:, :, 27:34])
            tile_map = torch.cat([*suit_maps, h], dim=2) + self.tile_pos_embed

            # Full 34-tile global self-attention across all suits and honors
            t_seq = tile_map.transpose(1, 2)
            t_seq = self.tile_attn1(t_seq)
            t_seq = self.tile_attn2(t_seq)
            tile_map = t_seq.transpose(1, 2)

            groups = [
                tile_map[:, :, 0:9],
                tile_map[:, :, 9:18],
                tile_map[:, :, 18:27],
                tile_map[:, :, 27:34],
            ]
            group_summaries = [
                torch.cat([g.mean(dim=-1), g.amax(dim=-1)], dim=1) for g in groups
            ]
            global_embedding = self.fusion(torch.cat(group_summaries, dim=1))
            return global_embedding, tile_map

    class GuobiaoTransformerActor(nn.Module):
        """v4 high-ceiling Guobiao 8-fan Mahjong Actor (~11M params, ONNX-compatible)."""

        ONNX_OUTPUT_NAMES = LightweightActor.ONNX_OUTPUT_NAMES
        TRAINING_ONLY_HEADS = {
            "value",
            "score_bucket_logits",
            "fan_family_logits",
            "opponent_fan_threat",
        }

        def __init__(self, config: ModelConfig) -> None:
            super().__init__()
            self.config = config
            self.tile_plane_count = config.tile_plane_count
            self.scalar_feature_count = config.scalar_feature_count
            self.discard_sequence_length = config.discard_sequence_length
            self.discard_event_feature_count = config.discard_event_feature_count
            channels = config.channels

            self.tile_encoder = SuitFusionTileEncoderV4(
                tile_plane_count=config.tile_plane_count,
                embedding_size=384,
                channels=channels,
            )
            self.policy_map_refine = ResidualPointwiseBlock(channels)
            self.risk_map_refine = ResidualPointwiseBlock(channels)

            self.scalar_encoder = nn.Sequential(
                nn.Linear(config.scalar_feature_count, 128),
                nn.SiLU(),
                nn.LayerNorm(128),
                nn.Linear(128, 128),
                nn.SiLU(),
                nn.LayerNorm(128),
            )
            self.event_encoder = EventTransformerEncoder(
                event_feature_count=config.discard_event_feature_count,
                sequence_length=config.discard_sequence_length,
                d_model=config.transformer_d_model,
                num_heads=config.transformer_heads,
                num_layers=config.transformer_layers,
                embedding_size=256,
            )

            combined_size = 384 + 128 + 256  # 768
            self.policy_trunk = nn.Sequential(
                nn.Linear(combined_size, 512),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(512),
                nn.Linear(512, 384),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(384),
            )
            self.risk_trunk = nn.Sequential(
                nn.Linear(combined_size, 512),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(512),
                nn.Linear(512, 384),
                nn.SiLU(),
                nn.Dropout(0.10),
                nn.LayerNorm(384),
            )

            self.discard_head = SpatialTileHead(
                tile_channels=channels,
                context_size=384,
                out_channels=1,
            )
            self.claim_head = HeadMLP(384, 7, hidden_size=192)
            self.self_kong_head = HeadMLP(384, 3, hidden_size=128)
            self.hu_head = HeadMLP(384, 2, hidden_size=128)
            self.fan_head = HeadMLP(384, 1, hidden_size=192)
            self.qualifying_fan_head = HeadMLP(384, 1, hidden_size=192)
            self.opponent_modeling = OpponentModelingHead(
                context_size=384,
                tile_channels=channels,
                num_opponents=3,
            )
            self.opponent_fan_threat_head = HeadMLP(384, 3, hidden_size=192)

            self.value_head = HeadMLP(384, 1, hidden_size=192)
            self.score_bucket_head = HeadMLP(384, 5, hidden_size=192)
            self.fan_family_head = HeadMLP(384, 8, hidden_size=192)

        def forward(
            self,
            tile_planes: torch.Tensor,
            scalar_features: torch.Tensor,
            discard_sequence: torch.Tensor,
        ) -> dict[str, torch.Tensor]:
            tile_global, tile_map = self.tile_encoder.forward_with_map(tile_planes)
            scalar_emb = self.scalar_encoder(scalar_features)
            event_emb = self.event_encoder(discard_sequence)
            fused = torch.cat([tile_global, scalar_emb, event_emb], dim=1)

            policy_hidden = self.policy_trunk(fused)
            risk_hidden = self.risk_trunk(fused)

            policy_map = self.policy_map_refine(tile_map)
            risk_map = self.risk_map_refine(tile_map)

            opponent_outputs = self.opponent_modeling(risk_hidden, risk_map)
            value = self.value_head(policy_hidden)
            discard_logits = self.discard_head(policy_map, policy_hidden).squeeze(1)

            return {
                "discard_logits": discard_logits,
                "claim_logits": self.claim_head(policy_hidden),
                "self_kong_logits": self.self_kong_head(policy_hidden),
                "hu_logits": self.hu_head(policy_hidden),
                "value_for_risk": value,
                "fan_value": self.fan_head(policy_hidden),
                "qualifying_fan_value": self.qualifying_fan_head(policy_hidden),
                "value": value,
                "score_bucket_logits": self.score_bucket_head(policy_hidden),
                "fan_family_logits": self.fan_family_head(policy_hidden),
                "opponent_fan_threat": self.opponent_fan_threat_head(risk_hidden),
                **opponent_outputs,
            }

else:

    class LightweightActor:  # type: ignore[no-redef]
        def __init__(self, *_args: object, **_kwargs: object) -> None:
            raise MissingTorchError("PyTorch is required: pip install torch")

    class GuobiaoTransformerActor:  # type: ignore[no-redef]
        def __init__(self, *_args: object, **_kwargs: object) -> None:
            raise MissingTorchError("PyTorch is required: pip install torch")


def build_model(config: ModelConfig) -> LightweightActor | GuobiaoTransformerActor:
    if config.arch_version >= 4 or config.tile_plane_count >= 34:
        return GuobiaoTransformerActor(config)
    return LightweightActor(config)
