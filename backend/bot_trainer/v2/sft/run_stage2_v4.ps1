$ErrorActionPreference = "Continue"
$Host.UI.RawUI.WindowTitle = "STAGE2_V4_PIPELINE"
$env:PYTHONUTF8 = "1"
$env:PYTHONIOENCODING = "utf-8"

$Root = "C:\Users\ZY\Desktop\Projects\dist\mahjong"
$Python = "C:\Python314\python.exe"
$Log = Join-Path $Root "stage2_v4.log"
Set-Location $Root

function Log-Step([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $msg
    Write-Host $line -ForegroundColor Cyan
    Add-Content -Path $Log -Value $line -Encoding utf8
}

"=== STAGE 2 V4 PIPELINE START $(Get-Date) ===" | Out-File -FilePath $Log -Encoding utf8

# 1. E2E Rust bot_arena check (v4 ONNX vs live v3 PPO ONNX)
if (Test-Path "backend\bot_trainer\v2\sft\checkpoints_v4_smoke\smoke_v4.onnx") {
    Log-Step "1. Rust bot_arena E2E check: smoke_v4.onnx (V4) vs live sft.onnx (V3) [16 deals]"
    & .\backend\target\release\bot_arena.exe `
        --candidate fixed `
        --candidate-model backend\bot_trainer\v2\sft\checkpoints_v4_smoke\smoke_v4.onnx `
        --baseline fixed `
        --baseline-model backend\assets\sft\sft.onnx `
        --deals 16 --threads 4 --seed 42 2>&1 | Tee-Object -FilePath $Log -Append
    if ($LASTEXITCODE -ne 0) {
        Log-Step "ERROR: bot_arena E2E check failed with exit code $LASTEXITCODE"
        exit 1
    }
    Log-Step "1. E2E check PASSED! Cleaning smoke temp directories..."
    Remove-Item -Recurse -Force backend\bot_trainer\v2\sft\out_v9_bench, backend\bot_trainer\v2\sft\checkpoints_v4_smoke -ErrorAction SilentlyContinue
}

# 2. Export Dataset v9 (safe quota + in-place append merge to avoid 2x disk spike)
$OutV9 = "backend\bot_trainer\v2\sft\out_v9"
$HasV9 = (Test-Path "$OutV9\metadata.json") -and (Test-Path "$OutV9\train.jsonl") -and (Test-Path "$OutV9\val.jsonl")
if (-not $HasV9) {
    $BotZoneOut = "backend\bot_trainer\v2\sft\out_v9_botzone"
    $Datasets2Out = "backend\bot_trainer\v2\sft\out_v9_datasets2"
    $HasBotZone = (Test-Path "$BotZoneOut\metadata.json") -and (Test-Path "$BotZoneOut\train.jsonl") -and (Test-Path "$BotZoneOut\val.jsonl")

    if (-not $HasBotZone) {
        Remove-Item -Recurse -Force $BotZoneOut -ErrorAction SilentlyContinue
        Log-Step "2a. Exporting BotZone data.txt (schema 9, 16 workers)..."
        & .\backend\target\release\export_bot_dataset_v2.exe `
            --input backend\bot_trainer\datasets\data.txt `
            --output $BotZoneOut `
            --workers 16 --progress-every 10000 2>&1 | Tee-Object -FilePath $Log -Append
        if ($LASTEXITCODE -ne 0) {
            Log-Step "ERROR: BotZone export failed ($LASTEXITCODE)"
            exit 1
        }
    } else {
        Log-Step "2a. Reusing completed BotZone export at $BotZoneOut."
    }

    if (Test-Path "backend\bot_trainer\datasets2") {
        Remove-Item -Recurse -Force $Datasets2Out -ErrorAction SilentlyContinue
        Log-Step "2b. Exporting datasets2 (schema 9, safe quota --max-matches 200000, 16 workers)..."
        & .\backend\target\release\export_bot_dataset_v2_datasets2.exe `
            --input backend\bot_trainer\datasets2 `
            --output $Datasets2Out `
            --max-matches 200000 `
            --workers 16 --progress-every 10000 2>&1 | Tee-Object -FilePath $Log -Append
        if ($LASTEXITCODE -ne 0) {
            Log-Step "ERROR: datasets2 export failed ($LASTEXITCODE)"
            exit 1
        }

        Log-Step "2c. In-place merging BotZone + datasets2 into $OutV9 (zero 2x disk spike)..."
        Remove-Item -Recurse -Force $OutV9 -ErrorAction SilentlyContinue
        Move-Item $BotZoneOut $OutV9
        & $Python -c "import shutil; from pathlib import Path; dst = Path('backend/bot_trainer/v2/sft/out_v9'); src = Path('backend/bot_trainer/v2/sft/out_v9_datasets2'); assert (dst / 'metadata.json').read_text(encoding='utf-8') == (src / 'metadata.json').read_text(encoding='utf-8'), 'metadata mismatch'; [ (shutil.copyfileobj(sf.open('rb'), (dst / name).open('ab'), 16*1024*1024), sf.unlink()) for name in ('train.jsonl', 'val.jsonl', 'test.jsonl') for sf in [src / name] if sf.exists() ]" 2>&1 | Tee-Object -FilePath $Log -Append
        if ($LASTEXITCODE -ne 0) {
            Log-Step "ERROR: in-place merge failed ($LASTEXITCODE)"
            exit 1
        }
        Remove-Item -Recurse -Force $Datasets2Out -ErrorAction SilentlyContinue
    } else {
        Log-Step "2b. datasets2 not found; moving BotZone export to $OutV9"
        Move-Item $BotZoneOut $OutV9
    }
    Log-Step "2. Dataset v9 export complete!"
} else {
    Log-Step "2. Existing Dataset v9 found at $OutV9; skipping export."
}

# 3. Train SFT v4 (GuobiaoTransformerActor) on RTX A3000 12GB
$CkptDir = "backend\bot_trainer\v2\sft\checkpoints_v4"
Log-Step "3. Starting SFT v4 training (GuobiaoTransformerActor, BF16, bs=1024x4=4096, 10 epochs)..."
& $Python backend\bot_trainer\v2\sft\train.py `
    --data $OutV9 `
    --output $CkptDir `
    --epochs 10 `
    --batch-size 1024 `
    --grad-accum-steps 4 `
    --num-workers 4 `
    --prefetch-factor 2 `
    --shuffle-mode chunked `
    --shuffle-chunk-size 1024 `
    --lr 6e-4 `
    --lr-min 1.5e-5 `
    --weight-decay 2e-4 `
    --winner-weight-boost 1.15 `
    --early-stop-patience 3 2>&1 | Tee-Object -FilePath $Log -Append
if ($LASTEXITCODE -ne 0) {
    Log-Step "ERROR: SFT v4 training failed ($LASTEXITCODE)"
    exit 1
}

# 4. Export best SFT v4 checkpoint to single-file ONNX
$OnnxOut = "$CkptDir\sft_v4.onnx"
Log-Step "4. Exporting best.pt -> $OnnxOut..."
& $Python backend\bot_trainer\v2\sft\export_onnx.py `
    --checkpoint "$CkptDir\best.pt" `
    --output $OnnxOut 2>&1 | Tee-Object -FilePath $Log -Append
if ($LASTEXITCODE -ne 0) {
    Log-Step "ERROR: ONNX export failed ($LASTEXITCODE)"
    exit 1
}

# 5. Initial 400-deal duplicate arena benchmark vs live PPO v4
Log-Step "5. Running 400-deal duplicate arena: SFT v4 vs live PPO v4 (sft.onnx)..."
& .\backend\target\release\bot_arena.exe `
    --candidate fixed `
    --candidate-model $OnnxOut `
    --baseline fixed `
    --baseline-model backend\assets\sft\sft.onnx `
    --deals 400 --threads 12 --seed 20261206 `
    --json-out "$CkptDir\arena_400_vs_ppo_v4.json" 2>&1 | Tee-Object -FilePath $Log -Append

Log-Step "=== STAGE 2 V4 PIPELINE ALL DONE ==="
