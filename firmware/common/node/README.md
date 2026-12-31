# node: what canary-sense, canary-vision and canary-sentinel share

The parts of the three headless products that are the same code: the Wi-Fi
shim over the fleet's one supervisor, the `_securacv._tcp` advert, the signed
pull-OTA glue, the heap diagnostics and the NVS-backed runtime config
(identity, Wi-Fi and broker credentials). Each product used to carry its own
copy.

- **Compiled into each product.** These files read the product's
  `canary/config.h` (and `runtime_config.cpp` its secrets header), so every env names them in its `build_src_filter`
  (`firmware/envs/platformio/canary-{sense,vision,sentinel}.ini`) and has
  `-I common/node`. That is why the includes read `canary/net/wifi_mgr.h`.
- **Not a library.** `library.json` builds nothing on purpose: canary-vision's
  `lib_extra_dirs` names `firmware/common`, and the library finder would
  otherwise compile this folder a second time without the product's config.
- **What differs is in the product's `canary/config.h`**: its names, its
  tunables, and `SETUP_PRODUCT_NAME` / `SETUP_AP_CHANNEL` for the setup
  network. No product name belongs in this folder.
