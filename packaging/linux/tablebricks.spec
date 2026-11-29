%define debug_package %{nil}
%global _build_id_links none

Name:           tablebricks
Version:        %{pkg_version}
Release:        %{pkg_release}
Summary:        Native SQL client for PostgreSQL, MySQL, and SQLite
License:        MIT
URL:            https://github.com/rselbach/TableBricks
Packager:       Roberto Selbach <rselbach@rselbach.com>
Recommends:     libxkbcommon
Recommends:     libwayland-client
Recommends:     libX11
Recommends:     vulkan-loader
Recommends:     fontconfig
Recommends:     xdg-utils

%description
TableBricks is a fast, native desktop SQL client for inspecting schemas,
browsing and editing table data, and running queries against PostgreSQL,
MySQL, and SQLite databases.

%install
rm -rf %{buildroot}
install -d %{buildroot}/usr/bin
install -d %{buildroot}/usr/share/applications
install -d %{buildroot}/usr/share/icons/hicolor/512x512/apps
install -d %{buildroot}/usr/share/metainfo
install -m 0755 %{stage_dir}/usr/bin/tablebricks \
  %{buildroot}/usr/bin/tablebricks
install -m 0644 %{stage_dir}/usr/share/applications/com.rselbach.tablebricks.desktop \
  %{buildroot}/usr/share/applications/com.rselbach.tablebricks.desktop
install -m 0644 %{stage_dir}/usr/share/icons/hicolor/512x512/apps/com.rselbach.tablebricks.png \
  %{buildroot}/usr/share/icons/hicolor/512x512/apps/com.rselbach.tablebricks.png
install -m 0644 %{stage_dir}/usr/share/metainfo/com.rselbach.tablebricks.metainfo.xml \
  %{buildroot}/usr/share/metainfo/com.rselbach.tablebricks.metainfo.xml

%files
%attr(0755, root, root) /usr/bin/tablebricks
/usr/share/applications/com.rselbach.tablebricks.desktop
/usr/share/icons/hicolor/512x512/apps/com.rselbach.tablebricks.png
/usr/share/metainfo/com.rselbach.tablebricks.metainfo.xml
