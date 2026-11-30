#pragma once

#include <ntddk.h>
#include <windef.h>
#include <ks.h>
#include <ksmedia.h>
#include <portcls.h>
#include <stdunk.h>

#define SMVAD_POOL_TAG 'daMS'

// Supported PCM & IEEE Float ranges exposed to Windows Core Audio (44.1 / 48 / 96 kHz, 2..8 ch)
#define SMVAD_MIN_SAMPLE_RATE 44100
#define SMVAD_MAX_SAMPLE_RATE 96000
#define SMVAD_MAX_CHANNELS    8

// Pin IDs
enum {
    KSPIN_WAVE_RENDER_SINK = 0,
    KSPIN_WAVE_RENDER_SOURCE = 1,
};

enum {
    KSPIN_TOPO_WAVEOUT_SOURCE = 0,
    KSPIN_TOPO_LINEOUT_DEST = 1,
};

NTSTATUS CreateWaveRTMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID  ClassId,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_TYPE PoolType
);

NTSTATUS CreateTopologyMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID  ClassId,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_TYPE PoolType
);
