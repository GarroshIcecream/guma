# Record with: vhs docs/demo.tape   (run from the repository root)
Output docs/demo.gif

Require guma

Set Shell "zsh"
Set FontSize 30
Set Width 1800
Set Height 975
Set Theme "Dracula"
Set Padding 30
Set TypingSpeed 60ms
Set CursorBlink false

# --- Scan a real directory. Sizeable tree (the README's example is ~/Library).
Type "guma ~/Library"
Enter
Sleep 4s

# --- Walk down into the results
Down
Sleep 500ms
Down
Sleep 500ms
Down
Sleep 800ms
Enter
Sleep 1.5s

# --- Mark an entry
Space
Sleep 600ms

# --- Cycle the sort order (size -> name -> age)
Type "s"
Sleep 800ms
Type "s"
Sleep 800ms

# --- Filter down to something
Type "/"
Sleep 300ms
Type "cache"
Sleep 1s
Enter
Sleep 1.5s

# --- Jump to the reclaimable view
Type "c"
Sleep 2s

# --- Quit
Type "q"
Sleep 500ms
