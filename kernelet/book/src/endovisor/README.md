# Endovisor interfaces

The endovisor is the Linux kernel module that loads and runs kernelets, exposing a user-space interface to host programs and a host-service interface to vOSTD.

- [Carrier scheduling isolation and time slice extensions](carrier-scheduling.md) defines when the host must reconsider scheduling and how vOSTD can return a time slice extension.
- [Managing supplementary user CPU state](supplementary-user-cpu-state.md) explains why the carrier and the guest can defer copying some registers and defines the services that preserve them across thread switches.

<!-- TODO: Define the endovisor UAPI and the remaining host services. -->
