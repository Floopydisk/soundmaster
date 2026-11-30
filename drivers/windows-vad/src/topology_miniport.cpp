//
// SoundMaster Virtual Audio Device — Topology Miniport
// Exposes the virtual speaker endpoint descriptor (KSNODETYPE_SPEAKER) with
// software volume/mute topology so Windows Sound Settings renders a standard
// playback device.
//

#include "driver.h"

static KSDATARANGE g_TopoPinDataRanges[] = {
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

static PKSDATARANGE g_TopoPinRanges[] = {
    &g_TopoPinDataRanges[0]
};

static PCPIN_DESCRIPTOR g_TopoPins[] = {
    // Pin 0: Bridge input from WaveSpeaker
    {
        0, 0, 0,
        nullptr,
        {
            0, nullptr,
            0, nullptr,
            RTL_NUMBER_OF(g_TopoPinRanges), g_TopoPinRanges,
            KSPIN_DATAFLOW_IN,
            KSPIN_COMMUNICATION_NONE,
            &KSCATEGORY_AUDIO,
            nullptr,
            0
        }
    },
    // Pin 1: Virtual Speaker output endpoint
    {
        0, 0, 0,
        nullptr,
        {
            0, nullptr,
            0, nullptr,
            RTL_NUMBER_OF(g_TopoPinRanges), g_TopoPinRanges,
            KSPIN_DATAFLOW_OUT,
            KSPIN_COMMUNICATION_NONE,
            &KSNODETYPE_SPEAKER,
            nullptr,
            0
        }
    }
};

static PCCONNECTION_DESCRIPTOR g_TopoConnections[] = {
    { PCFILTER_NODE, KSPIN_TOPO_WAVEOUT_SOURCE, PCFILTER_NODE, KSPIN_TOPO_LINEOUT_DEST }
};

static PCFILTER_DESCRIPTOR g_TopoFilterDesc = {
    0,
    nullptr,
    sizeof(PCPIN_DESCRIPTOR),
    RTL_NUMBER_OF(g_TopoPins),
    g_TopoPins,
    0,
    0,
    nullptr,
    RTL_NUMBER_OF(g_TopoConnections),
    g_TopoConnections,
    0,
    nullptr
};

class CMiniportTopology : public IMiniportTopology, public CUnknown {
public:
    DECLARE_STD_UNKNOWN();

    explicit CMiniportTopology(PUNKNOWN Outer) : CUnknown(Outer) {}
    ~CMiniportTopology() override = default;

    STDMETHODIMP Init(
        _In_ PUNKNOWN      UnknownAdapter,
        _In_ PRESOURCELIST ResourceList,
        _In_ PPORTTOPOLOGY Port
    ) override {
        UNREFERENCED_PARAMETER(UnknownAdapter);
        UNREFERENCED_PARAMETER(ResourceList);
        UNREFERENCED_PARAMETER(Port);
        return STATUS_SUCCESS;
    }

    STDMETHODIMP GetDescription(_Out_ PPCFILTER_DESCRIPTOR* Description) override {
        *Description = &g_TopoFilterDesc;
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
};

STDMETHODIMP CMiniportTopology::NonDelegatingQueryInterface(REFIID Interface, PVOID* Object) {
    if (IsEqualGUIDAligned(Interface, IID_IUnknown)) {
        *Object = static_cast<PUNKNOWN>(static_cast<PMINIPORTTOPOLOGY>(this));
    } else if (IsEqualGUIDAligned(Interface, IID_IMiniport)) {
        *Object = static_cast<PMINIPORT>(this);
    } else if (IsEqualGUIDAligned(Interface, IID_IMiniportTopology)) {
        *Object = static_cast<PMINIPORTTOPOLOGY>(this);
    } else {
        *Object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    static_cast<PUNKNOWN>(*Object)->AddRef();
    return STATUS_SUCCESS;
}

NTSTATUS CreateTopologyMiniport(
    _Out_ PUNKNOWN* Unknown,
    _In_  REFCLSID  ClassId,
    _In_opt_ PUNKNOWN UnknownOuter,
    _In_  POOL_TYPE PoolType
)
{
    UNREFERENCED_PARAMETER(ClassId);
    UNREFERENCED_PARAMETER(PoolType);
    auto* miniport = new (NonPagedPoolNx, SMVAD_POOL_TAG) CMiniportTopology(UnknownOuter);
    if (miniport == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    *Unknown = static_cast<PUNKNOWN>(static_cast<PMINIPORTTOPOLOGY>(miniport));
    (*Unknown)->AddRef();
    return STATUS_SUCCESS;
}
