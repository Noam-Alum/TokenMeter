# Build with packaging/rpm/build.sh, which creates Source0 and Source1.
# The build is offline: every crate comes from the vendor tarball.

Name:           tokenmeter
# Filled from crates/tokenmeter/Cargo.toml by packaging/rpm/build.sh.
Version:        @VERSION@
Release:        1%{?dist}
Summary:        Transparent inference gateway that allocates vLLM throughput by group policy
License:        Apache-2.0
URL:            https://github.com/Noam-Alum/TokenMeter

Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz
Source2:        config.toml
Source3:        tokenmeter.service
Source4:        tokenmeter.sysusers
Source5:        tokenmeter.sysconfig
Source6:        tokenmeter.logrotate
Source7:        tokenmeter.rsyslog

# Distro Rust toolchain and the %%cargo_* macros (MSRV 1.85).
BuildRequires:  rust-toolset >= 1.85
BuildRequires:  systemd-rpm-macros
Requires:       logrotate
# Writes /var/log/tokenmeter/tokenmeter.log from the journal.
Requires:       rsyslog
%{?systemd_requires}
%{?sysusers_requires_compat}

%description
TokenMeter is a transparent inference gateway in front of vLLM. It identifies
users by source IP through the Domain Controller, loads group policy from
/etc/tokenmeter/groups, and allocates shared inference throughput to groups
and users.

%prep
# -a1 unpacks the vendored crates into vendor/; %%cargo_prep -v points cargo
# at them and sets the distro's hardened build flags and debuginfo.
%autosetup -n %{name}-%{version} -a1
%cargo_prep -v vendor

%build
%cargo_build
# Bundled crates and their licenses, shipped with the package.
%cargo_vendor_manifest
%{cargo_license_summary}
%{cargo_license} > LICENSE.dependencies

%check
%cargo_test

%install
install -D -m 0755 target/rpm/tokenmeter %{buildroot}%{_bindir}/tokenmeter
install -D -m 0644 %{SOURCE3} %{buildroot}%{_unitdir}/tokenmeter.service
install -D -m 0644 %{SOURCE4} %{buildroot}%{_sysusersdir}/tokenmeter.conf
install -D -m 0640 %{SOURCE2} %{buildroot}%{_sysconfdir}/tokenmeter/config.toml
install -d -m 0750 %{buildroot}%{_sysconfdir}/tokenmeter/groups
install -D -m 0644 %{SOURCE5} %{buildroot}%{_sysconfdir}/sysconfig/tokenmeter
install -D -m 0644 %{SOURCE6} %{buildroot}%{_sysconfdir}/logrotate.d/tokenmeter
install -D -m 0644 %{SOURCE7} %{buildroot}%{_sysconfdir}/rsyslog.d/tokenmeter.conf
install -d -m 0750 %{buildroot}%{_localstatedir}/log/tokenmeter
# The scheduler plugin runs inside vLLM's Python, not on this package's behalf.
install -d %{buildroot}%{_datadir}/tokenmeter/vllm-scheduler/tokenmeter_scheduler
install -m 0644 vllm-scheduler/tokenmeter_scheduler/*.py \
    %{buildroot}%{_datadir}/tokenmeter/vllm-scheduler/tokenmeter_scheduler/

%pre
# The user must exist before files owned by it are installed.
%sysusers_create_compat %{SOURCE4}

%post
%systemd_post tokenmeter.service
# Load /etc/rsyslog.d/tokenmeter.conf.
/usr/bin/systemctl try-restart rsyslog.service >/dev/null 2>&1 || :

%preun
%systemd_preun tokenmeter.service

%postun
%systemd_postun_with_restart tokenmeter.service
if [ "$1" -eq 0 ]; then
    # Drop the removed rsyslog rule.
    /usr/bin/systemctl try-restart rsyslog.service >/dev/null 2>&1 || :
fi

%files
%license LICENSE LICENSE.dependencies cargo-vendor.txt
%doc docs/scheduler-operations.md
%{_bindir}/tokenmeter
%{_unitdir}/tokenmeter.service
%{_sysusersdir}/tokenmeter.conf
%{_datadir}/tokenmeter/
%dir %attr(0750,root,tokenmeter) %{_sysconfdir}/tokenmeter
%dir %attr(0750,root,tokenmeter) %{_sysconfdir}/tokenmeter/groups
# Holds the LDAP password and vLLM token: readable by the service only.
%config(noreplace) %attr(0640,root,tokenmeter) %{_sysconfdir}/tokenmeter/config.toml
%config(noreplace) %{_sysconfdir}/sysconfig/tokenmeter
%config(noreplace) %{_sysconfdir}/logrotate.d/tokenmeter
%config(noreplace) %{_sysconfdir}/rsyslog.d/tokenmeter.conf
# Written by rsyslog, not by the service.
%dir %attr(0750,root,root) %{_localstatedir}/log/tokenmeter

%changelog
* Sun Dec 06 2026 Noam Alum <noam.alum@gmail.com> - 0.1.0-1
- Initial package: gateway binary, systemd unit, default configuration,
  journald logging with an rsyslog copy in /var/log/tokenmeter and log
  rotation.
