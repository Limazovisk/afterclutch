# Como o AfterClutch funciona por dentro

Um programa só, em Rust: grava os últimos segundos do jogo, tira pedaços do meio do clipe e exporta no tamanho do Discord.
Lista os vídeos de `Vídeos\Clipes` (gravados por ele) e `Vídeos\Ascent`, e salva em `Vídeos\Clipes editados`. O original nunca é alterado.

- Abrir: atalho "AfterClutch" na área de trabalho, ou `AfterClutch.exe <video>` para outro arquivo.
- Fechar no X desmonta a janela e a gravação continua, com o ícone perto do relógio. Fechar de vez: botão direito no
  ícone. Com a gravação desligada, o X fecha o programa.
- Teclas: `S` corta na agulha (troca em Configurações > Atalhos), `Del` apaga o pedaço selecionado, `Q` tira tudo antes da agulha, `W` tudo depois, `Espaço` toca, setas andam um quadro
  (com `Shift`, um segundo), `Ctrl+Z` desfaz, `Ctrl+Shift+Z` refaz, `Ctrl`+rolagem aproxima.
- Sair ou fechar com um corte não exportado pergunta antes de descartar; o corte não fica guardado.
- Exportar: x264 CRF 18, com todas as faixas de áudio. Sem nenhum corte, copia sem recomprimir.
- Sons no clipe exportado: com faixas separadas, dá para desligar cada uma; o arquivo sai com uma mistura só das ligadas.
  A prévia continua tocando tudo.
- Discord: 20 ou 50 MB, em duas passadas, só com a faixa que mistura todos os sons. A resolução
  (1080p a 360p) depende da duração; se passar do limite, tenta de novo menor.

## Transmissão (Twitch, Kick e YouTube)
- `Plataforma` (`live.rs`) guarda o que muda de uma para outra: servidor, taxa e painel.
- **Vários canais juntos:** a placa comprime uma imagem só, e cada canal é uma `Saida`, com fila, conexão, religação e números próprios. Um que cai, demora ou recusa
  não mexe nos outros, e a live acaba junto com o último. `juntar` põe um canal no meio da live (ou de novo um que saiu), `tirar` tira só ele.
  A taxa é a mesma para todos: a menor recomendada entre os escolhidos. Na tela, a escolha para mais de um canal fica em `live_taxas.varios`, e os ligados, em `live_plataformas`.
- Ensaio só com a Twitch sozinha: com outro canal junto, todos aparecem ao vivo.
- **Mixer** (`mixer.rs`): cada som tem volume e mudo só para a live, em rampa curta. O clipe e a gravação não mudam. Os níveis só são medidos enquanto a página pergunta. Na tela, o volume vale na hora e o arquivo é gravado 250 ms depois da última mudança, porque cada comando roda na própria linha e gravações seguidas podem terminar fora de ordem.
- A taxa é escolhida por plataforma (`live_taxas`, em kbps; zero é a recomendada). Acima do que a plataforma pede, a página avisa, mas deixa.
- Só a Twitch tem ensaio e teste de conexão. Nas outras, `destino` não devolve nada para um ensaio: pedir um nunca põe o canal no ar.
- A live não pertence à gravação. `entrar_ao_vivo` (`lib.rs`) cria a `Live`, que tem linhas próprias; e a captura da live (`Uso::Live`) envia para ela a cada
  quadro. Por isso ela não depende dos clipes nem da gravação, e pode começar sem jogo aberto. No **ensaio** da Twitch, que vem ligado, o canal não aparece ao vivo.
- **Fontes externas** (`fontes.rs`): os alertas que os sites entregam como página. Cada página roda escondida no WebView2, e a imagem é colada só na live e na prévia. Só abre
  ao vivo ou com a página Transmitir à vista. O som é o canal "Alertas" do mixer, que não entra no clipe nem na gravação. O link fica em `fontes.chave`, protegido pelo Windows, e nunca volta para a tela
  nem entra no registro.
- Até três quadros esperam o codificador da live. Antes, com a placa muito ocupada, cada atraso virava um quadro perdido.
- "Já volto" (`volto.rs` desenha, `capture::ja_volto` envia): entra com o jogo minimizado ou fechado, ou quando falta imagem por 0,5 s. O som é cortado no mesmo quadro. A troca é sempre em quadro inteiro.
- Sem som do jogo, `Montagem` completa com silêncio, sem buraco: as duas faixas nunca param.
- Mudo: `audio::silenciar` age só na mistura da live. A tecla (Ctrl + F9 de fábrica) só é ocupada durante a live.
- Queda: depois de entrar no ar, tenta voltar por 5 minutos e avisa dentro do jogo. Recusa na primeira tentativa encerra na hora.
- `gravador/src/live.rs`: fila, tempos e resultado. A captura da live comprime a imagem dela (`Transmissao`, em `capture.rs`) e o som "Tudo"
  tem um AAC próprio de 160 kbps. Imagem e som somam 6.000 kbps em 1080p e 4.500 em 720p (no YouTube, 9.000 e 6.000), com quadro inteiro a cada 2 s.
- `gravador/src/rtmp.rs`: o envio (RTMP), escrito aqui. `gravador/src/tls.rs`: a criptografia e a conferência do certificado, feitas pelo Windows (SChannel).
  O FFmpeg não participa: na linha de comando dele, qualquer programa do PC leria a chave.
- `gravador/src/chave.rs`: cada chave fica em um arquivo (`transmissao.chave`, `transmissao-kick.chave`, `transmissao-youtube.chave`), protegida pelo Windows (DPAPI). Ela nunca volta para a tela nem entra em registro.
- O codificador da live liga em uma linha à parte (`Preparo`, em `capture.rs`): leva mais de 100 ms, e na linha da captura o clipe congelava nesse instante.
- Prévia (`gravador/src/previa.rs`): as páginas Transmitir e Gravar vídeo pedem `/aovivo/live` e `/aovivo/gravacao`, e a placa de vídeo encolhe para 360p a mesma textura que vai para o codificador. Vai em NV12 e a
  própria tela desenha (`VideoFrame`), sem conversão. Um segundo sem pedido e tudo é solto: outra página, janela minimizada ou coberta (`coberta`, em `main.rs`) não custam nada.
  Antes da live, mostra o que iria ao ar; durante ela, só o que está indo, com a "Já volto". `CORTA_COBERTA=1` liga a regra da janela coberta nos testes com `CORTA_FORA`.
- O teste (`testar_live`) envia uma imagem inventada e um tom por 20 s, com `?bandwidthtest=true`: a Twitch recebe, mas o canal não aparece ao vivo.
- Só na compilação de teste, `CORTA_LIVE=rtmp://127.0.0.1:<porta>/<app>/<nome>` (ou `rtmps://`) troca a Twitch por um servidor neste PC.
  Três endereços separados por `;` valem para Twitch, Kick e YouTube, nessa ordem. Outro endereço é ignorado. `CORTA_LIVE_ALTURA`: 1080 ou 720.
- Com `CORTA_FORA`, a live só fala com `CORTA_LIVE`: um teste por script nunca põe um canal no ar. A pasta de dados também é outra (`AfterClutch-roteiro`).
- `CORTA_FRENTE=<arquivo>` com "frente", "atras" ou "fechado" finge o jogo. `CORTA_VOZ=1` faz o som dos programas contar como voz, para testar o mudo.
- A porta de controle da janela (9377) só abre com `CORTA_FORA`. Com uma pessoa colando a chave, ela fica fechada.
- `cargo test -- --ignored plataformas_atendem` fala com as três até a hora de mandar a chave, e para ali.
- Sem quadros B, taxa presa em um segundo (`firme`). Conexão que cai religa em 1, 2, 4 e 8 s; fila acima de 3 s é descartada.
- Para medir sem o peso da versão de teste: `cargo build --release --config profile.release.debug-assertions=true`.
- Falta: live longa com jogo de verdade, placas NVIDIA e Intel, e uma live de verdade no Kick e no YouTube.

## Atualização
- `src/atualizar.rs`: com a janela aberta, consulta a última versão no GitHub, baixa o instalador para `%LOCALAPPDATA%\AfterClutch\atualizacao` e confere o
  SHA-256 que o GitHub informa. Ao reiniciar, chama o instalador com `/SILENT /atualizar=1`, que espera o programa fechar e abre a versão nova.
- O nome do arquivo no release precisa continuar `AfterClutch-Instalador.exe`, e a etiqueta, `vX.Y.Z`.
- Em teste, `CORTA_VERSAO=file:///<json>` faz um arquivo passar pela resposta do GitHub.
- O que mudou: depois de atualizar, a janela mostra um quadro uma vez. O texto fica em `NOVIDADES`, em `ui/index.html`: a cada versão, escreva lá
  antes de publicar (um teste falha se faltar). `src/novidades.rs` guarda no arquivo `versao` até onde a pessoa já viu; primeira instalação não mostra nada.
- Etiqueta "Novo": quem atualizou vê a marca ao lado da função que mudou, até usar. Ponha `data-novo="versão nome"` no botão ou no título
  dela; na versão seguinte, troque pelas funções novas. O que falta ver fica em `localStorage.novos`.

## Clipes e gravação
- **Três usos separados** (`Uso`, em `mostrar.rs`): clipe, gravação e live. Cada um tem a sua `Captura` (`lib.rs`), com imagem, som, codificador e ajustes próprios, e só existe enquanto é usado.
  Nada do que muda em um recomeça o outro. Os ajustes dos clipes ficam soltos em `gravador.json`; os da gravação, em `gravar`; os da live, em `transmitir`. `ajustes::atualizar` copia os antigos uma vez.
  Microfone (aparelho, volume e tecla), câmera escolhida e lista de jogos valem para os três.
- O player do Windows toca a faixa de som de maior taxa declarada (no empate, a última) e ignora a marca de faixa ligada. Por isso a mistura, sempre a primeira, leva 192 kbps e as outras 160 (`taxa_do_som`, em `mux.rs`, e `SOM`, em `motor.rs`). Com taxas iguais, um Discord em silêncio deixava o clipe mudo. O Windows Media Player antigo usa outra regra: a faixa no idioma do Windows e, sem nenhuma, a última; por isso só a mistura leva o idioma (`idioma`, em `mux.rs`). VLC e navegadores seguem a marca de faixa ligada.
- Os ajustes são salvos na ordem em que a tela manda, e quem salva avisa (`RELER`): dois no mesmo instante ficam com a mesma hora no arquivo, e o segundo passava despercebido.
- O Windows só deixa copiar a tela uma vez por programa: `Tela` (`capture.rs`) faz essa cópia e cada captura lê a dela (`Leitor`). A câmera também tem uma leitura só (`camera.rs`), dividida entre quem pedir.
- Placas AMD (`gravador/src/amd.rs`): com o jogo ocupando a tela, a imagem vem da captura do próprio driver (AMF, "AMD Direct Capture"), e clipes e gravação usam o codificador dele. A cópia de tela do Windows tira do jogo o caminho direto até o monitor, mesmo copiando pouco; esta não.
  Ela espera pela imagem com a placa lotada, por isso tem linha e conexão próprias (`Direta`): na linha da captura, o clipe perdia quadros. `DuplicateOutput` fica sempre ligado: sem ele, o jogo de teste perdeu 31% do FPS.
  Voltam para o caminho do Windows: outras placas, HDR, formatos de cor desconhecidos, modo "Tela inteira" (precisa do mouse), três erros seguidos, ou a placa ter reiniciado (arquivo `sem-amd`, vale até a próxima versão). A live fica no codificador do Windows, que segura a taxa. Com o jogo ocupando a tela, em uma gravação só, no tamanho da tela e sem webcam nem prévia aberta, a imagem vai da captura direto para um segundo codificador, que converte as cores sozinho; fora disso, ou se a placa recusar, o quadro vai pelo caminho comum. Em testes, `CORTA_SEM_AMD=captura`, `codificador` ou `direto` desliga cada parte, e `recusa` imita uma placa que não aceita a imagem direta.
- A imagem da tela só entra no lugar do jogo com ele na frente, visível e cobrindo tudo há meio segundo (`jogo::ocupa`, conferido em `Leitor::serve` na hora de copiar). Fora disso vale a janela dele, mesmo preta. Até a 1.7.0, a tela servia de reserva quando a janela demorava, e um jogo carregando deixava no clipe o que estava atrás.
- Gravando ou no ar, o que não dá para mudar andando (qualidade e faixas do arquivo) espera a próxima vez. Imagem, volumes e webcam dentro da imagem valem na hora.
- Sem ajuste nenhum salvo, os clipes já vêm ligados e a tela abre o tutorial (`PASSOS`, em `ui/index.html`). Fechar o tutorial salva os ajustes, e ele não volta sozinho.
- Os clipes ligam na faixa de cima ou em Configurações > Clipes. Só guardam com um jogo aberto, a não ser no modo "Tela inteira".
- Guarda os últimos segundos já comprimidos pela placa de vídeo, em arquivos temporários de 16 MB
  (`%LOCALAPPDATA%\AfterClutch\temporario`), apagados sozinhos. A tecla (F10 de fábrica) salva em
  `Vídeos\Clipes` ou na pasta escolhida: tesoura e duas notas subindo, salvou; duas notas graves descendo, não salvou.
- Tela inteira (`tela` nos ajustes): grava o monitor principal o tempo todo e desenha o ponteiro do mouse, que a captura do Windows
  entrega à parte (`Mouse`, em `capture.rs`). O clipe ganha o nome do jogo que está na frente ou "Tela". Os sons são os mesmos do modo jogo.
- Webcam (`gravador/src/camera.rs`): desligada de fábrica, e então não há linha, codificador nem câmera aberta. Ligada, entra na própria imagem: a
  captura cola o quadro mais novo dela (`Ultima`) por cima do jogo, na placa de vídeo, antes de comprimir (`Webcam`, em `capture.rs`). O lugar
  (`camera_lugar`) vale na hora, sem recomeçar. No modo separado (`camera_dentro` falso), vira a última faixa do
  MP4 (`handler_name` "Camera"), com horário próprio e desativada, para os players mostrarem só o jogo. A tela de corte copia essa faixa para
  `%LOCALAPPDATA%\AfterClutch\camera` enquanto o clipe está aberto, porque o player toca uma faixa de vídeo por arquivo. Posição e tamanho vão de 0 a 1;
  na exportação, as duas imagens são juntadas antes do corte. Prévia nos ajustes: a tela pede `/previa/<último número>` e recebe a imagem
  em RGBA, com metade do tamanho, a uns 15 quadros por segundo. Sem ninguém usando, a câmera fecha
  2 segundos depois do último pedido (saiu dos ajustes, minimizou ou trocou de janela). O lugar dos clipes fica também no
  `localStorage.camera` da janela, o mesmo que a tela de corte usa. Sem câmera no PC, `CORTA_CAMERA=<video>` faz um vídeo passar por ela no teste.
- Duração de 10 segundos a 30 minutos. Mudar só a duração ou a pasta não recomeça o trecho guardado.
- Pasta (`gravador/src/pastas.rs`): sem escolha, `Vídeos\Clipes` e `Vídeos\Clipes editados`. Na escolhida, os exportados ficam em `Editados`,
  dentro dela, e só aparece o que está solto na pasta. As usadas antes ficam em `pastas_antigas`, para os clipes delas não sumirem da tela.
  Se a pasta escolhida falhar na hora de salvar, o clipe vai para a de fábrica.
- Disco: com menos de 1 GB livre, o trecho guardado para de crescer; se o disco recusar a escrita, guarda só 300 MB, porque aí tudo fica na
  memória. Volta ao normal com 3 GB livres.
- Biblioteca: o botão direito em um clipe abre as opções dos três pontos. "Selecionar" (ou Ctrl + clique; Shift + clique
  pega o intervalo) marca vários, para copiar ou mandar para a Lixeira de uma vez. A seleção vale só para o que está à vista,
  e os clipes do Ascent nunca são excluídos por aqui. Em teste, `CORTA_VIDEOS=<pasta>` troca a pasta de vídeos,
  `CORTA_PASTA=<pasta>` responde à escolha de pasta e `CORTA_REPETIR=<segundos>` estica um `--testar` para conferir clipes longos.
- **Gravador de vídeo** (`gravador/src/gravacao.rs`): copia para um arquivo os pacotes comprimidos pela captura dela, quatro vezes por segundo, e solta cada um da memória (`Ring::de_passagem`). Parado, não existe linha
  nem arquivo. A captura que comprime nasce no clique, então nada de antes entra. O vídeo sai em pedaços de uns dois segundos que já tocam sozinhos; ao parar, só o índice é escrito. Se o PC desligar, a marca em
  `%LOCALAPPDATA%\AfterClutch\gravacao` faz a próxima abertura terminar o arquivo.
- Mixer da gravação (`mixer.rs`): a mesa `GRAVACAO` é separada da `LIVE` e guardada em `gravar_sons`. `CORTA_TOM=1` troca os sons por tons feitos dentro do programa, para medir sem tocar nada.
- O que aparece (`gravador/src/mostrar.rs`): jogo, tela inteira ou uma janela, com uma escolha para a gravação e outra para a live. Jogo e tela ficam no ajuste (`tela`); a janela é solta quando deixa de ser usada. O som da janela vem do programa
  dela e do que ele abriu; por isso o Explorador de Arquivos entra só com imagem.
- Notificação no canto superior direito por 3 segundos (`gravador/src/notificacao.rs`). Não rouba o foco, não recebe cliques e
  fica fora da captura. Em tela cheia exclusiva pode não aparecer. Para vê-la no clipe em teste: `CORTA_AVISO_NO_CLIPE=1`.
  `CORTA_DESENHO=<pasta> cargo test` grava o desenho e os sons para conferir.
- Atalhos (`atalho`, em `lib.rs`): tecla por `RegisterHotKey`; botão do mouse por consulta a cada 15 ms (`mouse.rs`), só com um escolhido e, para clipe e
  gravação, só com o jogo na frente. Nada de gancho de mouse nem entrada bruta: pesam a cada movimento e parecem trapaça para o anti-cheat.
- No Windows 10 (19041 em diante), o som de um programa abre como no OBS: com evento e sem conversão (`som_do_windows_10`, em `audio.rs`).
  Até a 1.7.0, a checagem exigia a compilação 20348 e o clipe saía só com o microfone. `CORTA_SOM10=1` testa esse caminho no Windows 11.
- Som: jogo, Discord, microfone, navegador e outros programas com som. A faixa 1 mistura só o que foi escolhido;
  depois vem uma faixa por escolha.
- Jogos: reconhece sozinho pela pasta da loja, pela lista do Modo de Jogo do Windows ou pela tela cheia exclusiva. O que
  errar se resolve em Configurações > Jogos (`Não é um jogo` ou `Adicionar`). Regras em `gravador/src/jogo.rs`.
- Um som para cada: navegadores e Discords (`NAVEGADORES` e `DISCORD` em `ajustes.rs`, `GRUPOS` na tela) entram juntos ou um por
  um, por `outros`. Jogos entram juntos em "Jogo", a não ser os de `jogos_separados` (faixa própria) e `jogos_fora` (sem som): assim
  um jogo novo nunca fica mudo sem querer. Microfones a mais ficam em `mics`. Quem tem faixa própria sai da faixa do grupo, para o
  som não entrar dobrado na mistura, e o aparelho que já é o microfone principal não abre de novo. A tecla de falar e o mudo da live
  valem para todos os microfones. O nome do canal na tela tem que ser igual ao da faixa (`track_names`).
- Microfone por tecla: opcional; a voz entra de 50 ms antes do aperto até 200 ms depois. Se o jogo rodar como
  administrador, o AfterClutch pode não enxergar a tecla.
- Qualidade: zero em altura, fps ou mbps significa recomendado para o PC (`gravador/src/qualidade.rs`).
- `Olhar` (`capture.rs`) escolhe a imagem: com o jogo na frente e ocupando a tela, a da tela; coberto ou em modo janela, só a da janela dele
  (`janela.rs`). A área de trabalho não entra no clipe. Minimizado, o jogo não desenha: a imagem para no último quadro. O som escolhido continua.
- A cópia da janela usa o Windows.Graphics.Capture. Sem o serviço CaptureService (muitos "otimizadores" o desativam), usa o PrintWindow, em até
  60 cópias por segundo: ~50 MB e ~37% de um núcleo enquanto o jogo está coberto (1080p, com live). Pelo
  Windows.Graphics.Capture: ~25 MB e ~14%. Ligar o serviço só vale depois de um novo login. `CORTA_JANELA=<título>` finge a janela do jogo no teste.
- Captura a tela (Desktop Duplication); não coloca nada dentro do jogo.
- Ajustes em `%LOCALAPPDATA%\AfterClutch\gravador.json`, registro em `gravador.log`. Jogos fora da lista de fábrica:
  adicione em Configurações > Jogos com o jogo aberto.
- Linha de comando: `AfterClutch.exe --testar 10 saida.mp4` grava a tela agora; `--listar` mostra microfones e programas com som;
  `--escondido` abre sem janela (usado ao iniciar com o Windows).

## Código
- `gravador/`: a gravação, como biblioteca: captura, som, trecho guardado e MP4. Partes vêm do bufferless (MIT, ver
  `LICENCA-bufferless.txt`). Roda em linha própria dentro do programa; `iniciar`, `encerrar`, `estado` e `reler` em `lib.rs`.
- `gravador/src/deposito.rs`: o trecho guardado no disco.
- `src/ponte.rs`: ligação entre a tela e a gravação.
- `src/motor.rs`: leitura, miniaturas, onda e exportação (FFmpeg do PATH). Cortes contados em quadros.
  Montagem: `Fonte` é cada clipe e `Trecho` é (clipe, primeiro quadro, quadro final), na ordem em que toca. O primeiro clipe aberto dá o
  tamanho e os quadros por segundo; os outros são convertidos e, com outra forma, ganham barras pretas. Cada volta a um clipe é uma entrada
  própria do FFmpeg, que começa um segundo antes do trecho: com uma leitura só, trechos fora de ordem ficariam todos na memória. Se os
  clipes têm faixas de som diferentes, sai só a mistura. Clipe único continua igual, inclusive a cópia sem recomprimir.
- `src/main.rs`: laço de eventos, janela criada e desmontada conforme o uso, e mensagens entre a tela e o motor.
- `build.rs`: grava o ícone dentro do programa. `ui/fonte/`: Geist, da Vercel (licença OFL).
- `src/unica.rs`: um programa só. Abrir de novo traz a janela do que já está rodando.
- `ui/index.html`: a tela inteira. Na montagem existe um segundo player, que já deixa o próximo pedaço carregado para a prévia não parar na
  emenda; com um clipe só, ele não é criado. Depois de mexer, checar o script como módulo (`node --check` em `.mjs`), que acusa função com nome
  repetido, e testar a linha do tempo com o mouse, não só por comando. `ui/gerar_icone.py` redesenha o ícone.

## Compilar
Precisa do Windows 10 2004 ou mais novo, do [Rust](https://rustup.rs) com as ferramentas do Visual C++ e do FFmpeg no PATH ou ao lado do programa.

- Programa: `cargo build --release`. Sai em `target/release/AfterClutch.exe`.
- Testes: `cargo test` e `cargo test --manifest-path gravador/Cargo.toml`.

A compilação sem `--release` abre a porta local 9377 para testar a tela por script, e `CORTA_FORA=1` abre a janela fora da tela; não use no dia a dia. Ela também usa
a pasta `AfterClutch-teste` (com `CORTA_FORA`, `AfterClutch-roteiro`).

## Memória e quadros (cuidados)
- Ligar o codificador da placa usa perto de 100 MB que depois ficam parados. Cinco segundos depois, `devolver_memoria` devolve
  isso ao Windows. No Gerenciador de Tarefas vale a coluna de memória em uso; a reservada continua perto de 115 MB.
- O codificador da AMD dorme um instante por quadro. Sem o relógio de 1 ms (`util::RelogioFino`) o vídeo perde quadros, e só às
  vezes, porque outro programa aberto pode estar acelerando o relógio. Conferir sempre o intervalo entre quadros do clipe.
- O driver já travou ao desligar o codificador em um teste: por isso a espera tem limite de 3 segundos.
- `--testar` nunca grava por cima: repetir o nome cria `nome (2).mp4`. Apague antes de medir.

## Montar o instalador
1. Instale o [Inno Setup 6.7](https://jrsoftware.org/isdl.php) só para o seu usuário.
2. Ponha em `instalador/deps/` o `ffmpeg-9.1-essentials_build.7z`, do [gyan.dev](https://www.gyan.dev/ffmpeg/builds/), e o
   `MicrosoftEdgeWebview2Setup.exe`, da [Microsoft](https://developer.microsoft.com/microsoft-edge/webview2/).
3. Rode `cargo fetch` e depois `powershell -ExecutionPolicy Bypass -File instalador/monta.ps1`. Sai em `instalador/saida/`.

- O `monta.ps1` embute a biblioteca do Visual C++, que falta em muitos PCs, e tira do programa os caminhos do PC de quem compila.
- Versão nova: mude `version` no `Cargo.toml`; nunca mude o `AppId`. Se mudar dependências, rode `python instalador/licencas.py`.
- Só foi testado em placa AMD (RX 7600). NVIDIA e Intel usam o mesmo caminho do Windows, sem teste.
