module.exports = function (api) {
  api.cache(true);
  // babel-preset-expo adds the Reanimated/Worklets plugin when react-native-worklets is installed.
  return { presets: ["babel-preset-expo"] };
};
