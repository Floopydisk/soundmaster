//
// SoundMaster Virtual Audio Device — WaveRT Miniport & Cyclic Buffer Stream
// Implements IMiniportWaveRT + IMiniportWaveRTStream with performance-counter
// paced DMA position simulation so WASAPI Shared/Exclusive/Loopback work natively.
//

#include "driver.h"

static KSDATARANGE_AUDIO g_WaveRenderFormats[] = {
    // 32-bit IEEE Float (2..8 channels, 44.1..96 kHz)
    {
        {
            sizeof(KSDATARANGE_AUDIO),
            0,
            0,
            0,
            STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
            STATICGUIDOF(KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
            STATICGUIDOF(KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
        },
        SMVAD_MAX_CHANNELS,
        32,
        32,
        SMVAD_MIN_SAMPLE_RATE,
        SMVAD_MAX_SAMPLE_RATE
    },
    // 16-bit & 24-bit & 32-bit PCM (2..8 channels, 44.1..96 kHz)
    {
        {
            sizeof(KSDATARANGE_AUDIO),
            0,
            0,
            0,
            STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
            STATICGUIDOF(KSDATAFORMAT_SUBTYPE_PCM),
            STATICGUIDOF(KSDATAFORMAT_SPECIFIER_WAVEFORMATEX)
        },
        SMVAD_MAX_CHANNELS,
        16,
        32,
        SMVAD_MIN_SAMPLE_RATE,
        SMVAD_MAX_SAMPLE_RATE
    }
};

static PKSDATARANGE g_WaveRenderPinRanges[] = {
    reinterpret_cast<PKSDATARANGE>(&g_WaveRenderFormats[0]),
    reinterpret_cast<PKSDATARANGE>(&g_WaveRenderFormats[1])
};

static KSDATARANGE g_BridgePinDataRanges[] = {
    {
        sizeof(KSDATARANGE),
        0,
        0,
        0,
        STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
        STATICGUIDOF(KSDATAFORMAT_SUBTYPE_ANALOG),
        STATICGUIDOF(KSDATAFORMAT_SPECIFIER_NONE)
    }
};

static PKSDATARANGE g_BridgePinRanges[] = {
    &g_BridgePinDataRanges[0]
};

static PCPIN_DESCRIPTOR g_WavePins[] = {
    // Pin 0: Host Render Sink (KS -> WaveRT cyclic buffer)
    {
        1, 1, 0,
        nullptr,
        {
            0, nullptr,
            0, nullptr,
            RTL_NUMBER_OF(g_WaveRenderPinRanges), g_WaveRenderPinRanges,
            KSPIN_DATAFLOW_IN,
            KSPIN_COMMUNICATION_SINK,
            &KSCATEGORY_AUDIO,
            nullptr,
            0
        }
    },
    // Pin 1: Bridge output to Topology miniport
    {
        0, 0, 0,
        nullptr,
        {
            0, nullptr,
            0, nullptr,
            RTL_NUMBER_OF(g_BridgePinRanges), g_BridgePinRanges,
            KSPIN_DATAFLOW_OUT,
            KSPIN_COMMUNICATION_NONE,
            &KSCATEGORY_AUDIO,
            nullptr,
            0
        }
    }
};

static PCNODE_DESCRIPTOR g_WaveNodes[] = {
    {
        0,
        nullptr,
        &KSNODETYPE_DAC,
        nullptr
    }
};

static PCCONNECTION_DESCRIPTOR g_WaveConnections[] = {
    { PCFILTER_NODE, KSPIN_WAVE_RENDER_SINK, 0, 1 },
    { 0, 0, PCFILTER_NODE, KSPIN_WAVE_RENDER_SOURCE }
};

static PCFILTER_DESCRIPTOR g_WaveFilterDesc = {
    0,
    nullptr,
    sizeof(PCPIN_DESCRIPTOR),
    RTL_NUMBER_OF(g_WavePins),
    g_WavePins,
    sizeof(PCNODE_DESCRIPTOR),
    RTL_NUMBER_OF(g_WaveNodes),
    g_WaveNodes,
    RTL_NUMBER_OF(g_WaveConnections),
    g_WaveConnections,
    0,
    nullptr
};

class CMiniportWaveRTStream : public IMiniportWaveRTStream, public CUnknown {
public:
    DECLARE_STD_UNKNOWN();

    CMiniportWaveRTStream(PUNKNOWN Outer)
        : CUnknown(Outer),
          m_PortStream(nullptr),
          m_State(KSSTATE_STOP),
          m_DmaBufferSize(0),
          m_BytesPerSecond(48000 * 2 * 4),
          m_BlockAlign(8),
          m_StartQpc({}),
          m_QpcFreq({}),
          m_PausedOffsetBytes(0) {}

    ~CMiniportWaveRTStream() override {
        if (m_PortStream != nullptr) {
            m_PortStream->Release();
            m_PortStream = nullptr;
        }
    }

    NTSTATUS Init(_In_ PPORTWAVERTSTREAM PortStream, _In_ PKSDATAFORMAT DataFormat) {
        m_PortStream = PortStream;
        m_PortStream->AddRef();
        (void)KeQueryPerformanceCounter(&m_QpcFreq);
        return SetFormat(DataFormat);
    }

    STDMETHODIMP AllocateAudioBuffer(
        _In_  ULONG                  RequestedSize,
        _Out_ PMDL*                  AudioBufferMdl,
        _Out_ ULONG*                 ActualSize,
        _Out_ ULONG*                 OffsetFromFirstPage,
        _Out_ MEMORY_CACHING_TYPE*   CacheType
    ) override {
        if (RequestedSize == 0 || m_PortStream == nullptr) {
            return STATUS_INVALID_PARAMETER;
        }
        ULONG aligned = (RequestedSize + m_BlockAlign - 1) / m_BlockAlign * m_BlockAlign;
        PMDL mdl = m_PortStream->AllocatePagesForMdl({ 0 }, aligned);
        if (mdl == nullptr) {
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        m_DmaBufferSize = aligned;
        *AudioBufferMdl = mdl;
        *ActualSize = aligned;
        *OffsetFromFirstPage = 0;
        *CacheType = MmCached;
        return STATUS_SUCCESS;
    }

    STDMETHODIMP_(VOID) FreeAudioBuffer(_In_opt_ PMDL AudioBufferMdl, _In_ ULONG BufferSize) override {
        UNREFERENCED_PARAMETER(BufferSize);
        if (AudioBufferMdl != nullptr && m_PortStream != nullptr) {
            m_PortStream->FreePagesFromMdl(AudioBufferMdl);
        }
        m_DmaBufferSize = 0;
    }

    STDMETHODIMP_(VOID) GetHWLatency(_Out_ KSRTAUDIO_HWLATENCY* HwLatency) override {
        HwLatency->FifoSize = 0;
        HwLatency->ChipsetDelay = 0;
        HwLatency->CodecDelay = 0;
    }

    STDMETHODIMP GetPositionRegister(_Out_ KSRTAUDIO_HWREGISTER* Register) override {
        UNREFERENCED_PARAMETER(Register);
        return STATUS_UNSUCCESSFUL;
    }

    STDMETHODIMP GetClockRegister(_Out_ KSRTAUDIO_HWREGISTER* Register) override {
        UNREFERENCED_PARAMETER(Register);
        return STATUS_UNSUCCESSFUL;
    }

    STDMETHODIMP SetFormat(_In_ PKSDATAFORMAT DataFormat) override {
        if (DataFormat->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEX)) {
            return STATUS_INVALID_PARAMETER;
        }
        auto* wf = reinterpret_cast<PKSDATAFORMAT_WAVEFORMATEX>(DataFormat);
        if (wf->WaveFormatEx.nSamplesPerSec < SMVAD_MIN_SAMPLE_RATE ||
            wf->WaveFormatEx.nSamplesPerSec > SMVAD_MAX_SAMPLE_RATE ||
            wf->WaveFormatEx.nChannels == 0 ||
            wf->WaveFormatEx.nChannels > SMVAD_MAX_CHANNELS ||
            wf->WaveFormatEx.nBlockAlign == 0) {
            return STATUS_NO_MATCH;
        }
        m_BytesPerSecond = wf->WaveFormatEx.nAvgBytesPerSec;
        m_BlockAlign = wf->WaveFormatEx.nBlockAlign;
        return STATUS_SUCCESS;
    }

    STDMETHODIMP SetState(_In_ KSSTATE State) override {
        if (State == KSSTATE_RUN && m_State != KSSTATE_RUN) {
            m_StartQpc = KeQueryPerformanceCounter(nullptr);
        } else if (State == KSSTATE_PAUSE && m_State == KSSTATE_RUN) {
            KSAUDIO_POSITION pos = {};
            if (NT_SUCCESS(GetPosition(&pos))) {
                m_PausedOffsetBytes = pos.PlayOffset;
            }
        } else if (State == KSSTATE_STOP) {
            m_PausedOffsetBytes = 0;
        }
        m_State = State;
        return STATUS_SUCCESS;
    }

    STDMETHODIMP GetPosition(_Out_ PKSAUDIO_POSITION Position) override {
        if (m_DmaBufferSize == 0) {
            Position->PlayOffset = 0;
            Position->WriteOffset = 0;
            return STATUS_SUCCESS;
        }
        ULONGLONG totalBytes = m_PausedOffsetBytes;
        if (m_State == KSSTATE_RUN && m_QpcFreq.QuadPart > 0) {
            LARGE_INTEGER now = KeQueryPerformanceCounter(nullptr);
            ULONGLONG elapsedTicks = static_cast<ULONGLONG>(now.QuadPart - m_StartQpc.QuadPart);
            totalBytes += (elapsedTicks * m_BytesPerSecond) / static_cast<ULONGLONG>(m_QpcFreq.QuadPart);
        }
        totalBytes = (totalBytes / m_BlockAlign) * m_BlockAlign;
        Position->PlayOffset = totalBytes % m_DmaBufferSize;
        Position->WriteOffset = Position->PlayOffset;
        return STATUS_SUCCESS;
    }

private:
    PPORTWAVERTSTREAM m_PortStream;
    KSSTATE           m_State;
    ULONG             m_DmaBufferSize;
    ULONG             m_BytesPerSecond;
    ULONG             m_BlockAlign;
    LARGE_INTEGER     m_StartQpc;
    LARGE_INTEGER     m_QpcFreq;
    ULONGLONG         m_PausedOffsetBytes;
};

STDMETHODIMP CMiniportWaveRTStream::NonDelegatingQueryInterface(REFIID Interface, PVOID* Object) {
    if (IsEqualGUIDAligned(Interface, IID_IUnknown)) {
        *Object = static_cast<PUNKNOWN>(static_cast<PMINIPORTWAVERTSTREAM>(this));
    } else if (IsEqualGUIDAligned(Interface, IID_IMiniportWaveRTStream)) {
        *Object = static_cast<PMINIPORTWAVERTSTREAM>(this);
    } else {
        *Object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    static_cast<PUNKNOWN>(*Object)->AddRef();
    return STATUS_SUCCESS;
}

class CMiniportWaveRT : public IMiniportWaveRT, public CUnknown {
public:
    DECLARE_STD_UNKNOWN();

    explicit CMiniportWaveRT(PUNKNOWN Outer) : CUnknown(Outer), m_Port(nullptr) {}

    ~CMiniportWaveRT() override {
        if (m_Port != nullptr) {
            m_Port->Release();
            m_Port = nullptr;
        }
    }

    STDMETHODIMP Init(
        _In_ PUNKNOWN      UnknownAdapter,
        _In_ PRESOURCELIST ResourceList,
        _In_ PPORTWAVERT   Port
    ) override {
        UNREFERENCED_PARAMETER(UnknownAdapter);
        UNREFERENCED_PARAMETER(ResourceList);
        m_Port = Port;
        m_Port->AddRef();
        return STATUS_SUCCESS;
    }

    STDMETHODIMP GetDescription(_Out_ PPCFILTER_DESCRIPTOR* Description) override {
        *Description = &g_WaveFilterDesc;
        return STATUS_SUCCESS;
    }

    STDMETHODIMP DataRangeIntersection(
        _In_  ULONG        PinId,
        _In_  PKSDATARANGE DataRange,
        _In_  PKSDATARANGE MatchingDataRange,
        _In_  ULONG        OutputBufferLength,
        _Out_ PVOID        ResultantFormat,
        _Out_ PULONG       ResultantFormatLength
    ) override {
        UNREFERENCED_PARAMETER(PinId);
        UNREFERENCED_PARAMETER(DataRange);
        UNREFERENCED_PARAMETER(MatchingDataRange);
        UNREFERENCED_PARAMETER(OutputBufferLength);
        UNREFERENCED_PARAMETER(ResultantFormat);
        UNREFERENCED_PARAMETER(ResultantFormatLength);
        return STATUS_NOT_IMPLEMENTED;
    }

    STDMETHODIMP NewStream(
        _Out_ PMINIPORTWAVERTSTREAM* Stream,
        _In_  PPORTWAVERTSTREAM      PortStream,
        _In_  ULONG                  Pin,
        _In_  BOOLEAN                Capture,
        _In_  PKSDATAFORMAT          DataFormat
    ) override {
        if (Capture || Pin != KSPIN_WAVE_RENDER_SINK) {
            return STATUS_INVALID_PARAMETER;
        }
        auto* s = new (NonPagedPoolNx, SMVAD_POOL_TAG) CMiniportWaveRTStream(nullptr);
        if (s == nullptr) {
            return STATUS_INSUFFICIENT_RESOURCES;
        }
        s->AddRef();
        NTSTATUS status = s->Init(PortStream, DataFormat);
        if (NT_SUCCESS(status)) {
            *Stream = static_cast<PMINIPORTWAVERTSTREAM>(s);
        } else {
            s->Release();
            *Stream = nullptr;
        }
        return status;
    }

    STDMETHODIMP GetDeviceDescription(_Out_ PDEVICE_DESCRIPTION DeviceDescription) override {
        RtlZeroMemory(DeviceDescription, sizeof(DEVICE_DESCRIPTION));
        DeviceDescription->Version = DEVICE_DESCRIPTION_VERSION2;
        DeviceDescription->Master = TRUE;
        DeviceDescription->ScatterGather = TRUE;
        DeviceDescription->Dma32BitAddresses = TRUE;
        DeviceDescription->Dma64BitAddresses = TRUE;
        DeviceDescription->InterfaceType = PCIBus;
        DeviceDescription->MaximumLength = 0x100000;
        return STATUS_SUCCESS;
    }

private:
    PPORTWAVERT m_Port;
};

STDMETHODIMP CMiniportWaveRT::NonDelegatingQueryInterface(REFIID Interface, PVOID* Object) {
    if (IsEqualGUIDAligned(Interface, IID_IUnknown)) {
        *Object = static_cast<PUNKNOWN>(static_cast<PMINIPORTWAVERT>(this));
    } else if (IsEqualGUIDAligned(Interface, IID_IMiniport)) {
        *Object = static_cast<PMINIPORT>(this);
    } else if (IsEqualGUIDAligned(Interface, IID_IMiniportWaveRT)) {
        *Object = static_cast<PMINIPORTWAVERT>(this);
    } else {
        *Object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    static_cast<PUNKNOWN>(*Object)->AddRef();
    return STATUS_SUCCESS;
}

NTSTATUS CreateWaveRTMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID  ClassId,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_TYPE PoolType
)
{
    UNREFERENCED_PARAMETER(ClassId);
    UNREFERENCED_PARAMETER(PoolType);
    auto* miniport = new (NonPagedPoolNx, SMVAD_POOL_TAG) CMiniportWaveRT(UnknownOuter);
    if (miniport == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    *Unknown = static_cast<PUNKNOWN>(static_cast<PMINIPORTWAVERT>(miniport));
    (*Unknown)->AddRef();
    return STATUS_SUCCESS;
}
