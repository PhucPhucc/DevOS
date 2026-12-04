Name: devos-intel-gpu
Version: @VERSION@
Release: 1%{?dist}
Summary: Optional Intel GPU counter access for DevOS
License: LicenseRef-DevOS-Undeclared
BuildArch: x86_64
Source0: intel-gpu-probe
Source1: intel-gpu-package
Requires: glibc-common, shadow-utils, coreutils
%global debug_package %{nil}

%description
Provides an administrator-managed helper for compatible Intel GPU counters.

%install
install -d -m 0700 %{buildroot}/usr/lib/devos-intel-gpu
install -m 0600 %{SOURCE0} %{buildroot}/usr/lib/devos-intel-gpu/intel-gpu-probe
install -m 0700 %{SOURCE1} %{buildroot}/usr/lib/devos-intel-gpu/intel-gpu-package

%pre
@HOOKS@
if [ "$1" -gt 1 ]; then devos_companion_action prepare; else devos_companion_fresh; fi

%post
@HOOKS@
devos_companion_action activate

%preun
@HOOKS@
if [ "$1" -eq 0 ]; then devos_companion_action remove; fi

%files
%dir %attr(0700,root,root) /usr/lib/devos-intel-gpu
%attr(0600,root,root) /usr/lib/devos-intel-gpu/intel-gpu-probe
%attr(0700,root,root) /usr/lib/devos-intel-gpu/intel-gpu-package
