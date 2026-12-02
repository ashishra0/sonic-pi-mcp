# Dumps the installed Sonic Pi's own metadata as JSON on stdout.
# Run by sonic-pi-mcp with Sonic Pi's bundled Ruby:  ruby --disable=gems -e <this> <server/ruby dir>
# Read-only: it loads Sonic Pi's library files (as Sonic Pi's doc generator does) and never
# contacts the running app. Anything that fails to load is reported in "warnings".
root = ARGV.fetch(0)
require "json"
require File.join(root, "core.rb")
require File.join(root, "lib/sonicpi/synths/synthinfo")
require File.join(root, "lib/sonicpi/scale")
require File.join(root, "lib/sonicpi/chord")

warnings = []
%w[core sound midi western_theory maths].each do |m|
  begin
    require File.join(root, "lib/sonicpi/lang/#{m}")
  rescue Exception => e
    warnings << "lang/#{m}: #{e.class}: #{e.message.to_s[0, 200]}"
  end
end

# JSON-safe scalar (defaults can be symbols, lambdas, infinities...)
def js(v)
  case v
  when Integer, true, false, nil then v
  when Float then v.finite? ? v : v.to_s
  when Array then v.map { |x| js(x) }
  else v.to_s
  end
end

si = SonicPi::Synths::SynthInfo
sound = lambda do |name|
  # all_fx strips the internal "fx_" prefix that get_info needs.
  info = si.get_info(name) || si.get_info("fx_#{name}")
  unless info
    warnings << "no info for #{name}"
    next nil
  end
  params = info.arg_info.map do |k, a|
    b = a[:bounds] || {}
    { name: k.to_s, default: js(a[:default]), doc: a[:doc].to_s,
      constraints: (a[:constraints] || []).map(&:to_s),
      min: js(b[:min]), max: js(b[:max]),
      slidable: !!a[:slidable], modulatable: !!a[:modulatable], bpm_scale: !!a[:bpm_scale] }
  end
  { name: name.to_s, doc: info.doc.to_s, introduced: info.introduced.to_s, params: params }
end

synths = si.all_synths.map { |n| sound.call(n) }.compact
fx = si.all_fx.map { |n| sound.call(n) }.compact
samples = si.grouped_samples.map do |g, v|
  { name: g.to_s, desc: v[:desc].to_s, samples: v[:samples].map(&:to_s) }
end
scales = SonicPi::Scale::SCALE.map { |k, v| [k.to_s, js(v)] }.to_h
chords = SonicPi::Chord::CHORD.map { |k, v| [k.to_s, js(v)] }.to_h

functions = []
vec_fns = []
if defined?(SonicPi::Lang::Core) && SonicPi::Lang::Core.respond_to?(:docs)
  SonicPi::Lang::Core.docs.each do |name, d|
    next if d[:hide]
    functions << {
      name: name.to_s, summary: d[:summary].to_s, doc: d[:doc].to_s,
      introduced: d[:introduced].to_s, accepts_block: !!d[:accepts_block],
      args: (d[:args] || []).map { |a| a.map(&:to_s) },
      opts: (d[:opts] || {}).map { |k, v| [k.to_s, v.to_s] }.to_h,
      examples: (d[:examples] || []).map(&:to_s)
    }
  end
  vec_fns = SonicPi::Lang::Core.vec_fns.map { |f| f[:name].to_s } rescue []
end

$stdout.write(JSON.generate({
  ruby_version: RUBY_VERSION, synths: synths, fx: fx, sample_groups: samples,
  scales: scales, chords: chords, functions: functions, vec_fns: vec_fns, warnings: warnings
}))
