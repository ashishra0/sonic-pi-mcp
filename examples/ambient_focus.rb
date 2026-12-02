# Generative ambient: slow pads plus a sparse, random pentatonic melody.
use_bpm 60

live_loop :pad do
  use_synth :dark_ambience
  play chord((ring :d3, :f3, :a2, :c3).tick, :major7), attack: 4, release: 8, amp: 0.4
  sleep 8
end

live_loop :melody do
  use_synth :pretty_bell
  with_fx :echo, phase: 0.75, decay: 6, mix: 0.4 do
    play scale(:d4, :minor_pentatonic).choose, amp: rrand(0.1, 0.3), release: 2 if one_in(2)
  end
  sleep [0.5, 1, 1.5].choose
end
