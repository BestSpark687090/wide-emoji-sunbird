// @description Stretches emoji-only messages' big emoji sideways
// @version 1.0.1
// @author BestSpark
// @platform linux-x86_64
// @permissions native

// Sunbird loads the copy in its native/ folder when the hash matches, and
// only downloads from this link when there is none. Upload it there to share
// the plugin.
const URL = "https://raw.githubusercontent.com/BestSpark687090/wide-emoji-sunbird/main/7c921c8a87dc3087d84760349dd4a15c20fe3d5a312086aaf6ede00dc4d1dac5.so";
const SHA256 = "7c921c8a87dc3087d84760349dd4a15c20fe3d5a312086aaf6ede00dc4d1dac5";

let library;

const settings = phoenix.settings.define({
  ratio: {
    type: "slider",
    title: "Width",
    description: "How many times as wide as tall an emoji gets",
    min: 1,
    max: 8,
    step: 0.5,
    default: 4,
    onChange: (value) => configure({ ratio: value }),
  },
  least: {
    type: "slider",
    title: "Minimum height",
    description: "Emoji shorter than this many pixels stay as they are, like those in sentences",
    min: 0,
    max: 100,
    step: 1,
    default: 36,
    onChange: (value) => configure({ least: value }),
  },
  anchor: {
    type: "select",
    title: "Stretch from",
    description: "Pick Left edge if emoji are cut off on the left",
    options: [
      { value: "center", label: "Middle" },
      { value: "left", label: "Left edge" },
    ],
    default: "center",
    onChange: (value) => configure({ anchor: value }),
  },
});

function configure(changed = {}) {
  if (library === undefined) return;
  const { ratio, least, anchor } = {
    ratio: settings.ratio,
    least: settings.least,
    anchor: settings.anchor,
    ...changed,
  };
  phoenix.native.call(library, "configure", `${ratio} ${least} ${anchor}`);
}

// Missing until native code is allowed in Sunbird's dialog, which reloads this.
if (phoenix.native) {
  phoenix.native.load(URL, SHA256).then(
    (id) => {
      library = id;
      configure();
    },
    (err) => phoenix.log.error(`wide-emoji did not load: ${err?.message ?? err}`),
  );
}
