//
// SoundMaster Virtual Audio Device — PortCls Adapter Entry Point
// Standard WDM WaveRT driver exposing a single virtual speaker render endpoint.
//

#include "driver.h"

static NTSTATUS InstallSubdevice(
    _In_ PDEVICE_OBJECT DeviceObject,
    _In_ PIRP           Irp,
    _In_ PWSTR          Name,
    _In_ REFGUID        PortClassId,
    _In_ REFGUID        MiniportClassId,
    _In_ PFNCREATEINSTANCE MiniportCreate,
    _In_ PRESOURCELIST  ResourceList,
    _Out_opt_ PUNKNOWN* OutPort
)
{
    PPORT port = nullptr;
    PUNKNOWN miniport = nullptr;
    NTSTATUS status = PcNewPort(&port, PortClassId);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = MiniportCreate(&miniport, MiniportClassId, nullptr, NonPagedPoolNx);
    if (!NT_SUCCESS(status)) {
        port->Release();
        return status;
    }

    status = port->Init(DeviceObject, Irp, miniport, nullptr, ResourceList);
    if (NT_SUCCESS(status)) {
        status = PcRegisterSubdevice(DeviceObject, Name, port);
    }

    if (NT_SUCCESS(status) && OutPort != nullptr) {
        *OutPort = port;
        (*OutPort)->AddRef();
    }

    miniport->Release();
    port->Release();
    return status;
}

static NTSTATUS StartDevice(
    _In_ PDEVICE_OBJECT DeviceObject,
    _In_ PIRP           Irp,
    _In_ PRESOURCELIST  ResourceList
)
{
    PUNKNOWN wavePort = nullptr;
    PUNKNOWN topoPort = nullptr;

    NTSTATUS status = InstallSubdevice(
        DeviceObject,
        Irp,
        L"WaveSpeaker",
        CLSID_PortWaveRT,
        CLSID_MiniportDriverDMus, // placeholder CLSID unused by factory
        CreateWaveRTMiniport,
        ResourceList,
        &wavePort
    );

    if (NT_SUCCESS(status)) {
        status = InstallSubdevice(
            DeviceObject,
            Irp,
            L"TopoSpeaker",
            CLSID_PortTopology,
            CLSID_MiniportDriverDMus,
            CreateTopologyMiniport,
            ResourceList,
            &topoPort
        );
    }

    if (NT_SUCCESS(status) && wavePort != nullptr && topoPort != nullptr) {
        // Connect WaveRT bridge output pin -> Topology bridge input pin so Windows
        // Core Audio recognizes a complete audio render endpoint automatically.
        status = PcRegisterPhysicalConnection(
            DeviceObject,
            wavePort,
            KSPIN_WAVE_RENDER_SOURCE,
            topoPort,
            KSPIN_TOPO_WAVEOUT_SOURCE
        );
    }

    if (wavePort != nullptr) {
        wavePort->Release();
    }
    if (topoPort != nullptr) {
        topoPort->Release();
    }

    return status;
}

static NTSTATUS AddDevice(
    _In_ PDRIVER_OBJECT DriverObject,
    _In_ PDEVICE_OBJECT PhysicalDeviceObject
)
{
    return PcAddAdapterDevice(
        DriverObject,
        PhysicalDeviceObject,
        StartDevice,
        2, // WaveSpeaker + TopoSpeaker
        0
    );
}

extern "C" NTSTATUS DriverEntry(
    _In_ PDRIVER_OBJECT  DriverObject,
    _In_ PUNICODE_STRING RegistryPath
)
{
    return PcInitializeAdapterDriver(
        DriverObject,
        RegistryPath,
        AddDevice
    );
}
